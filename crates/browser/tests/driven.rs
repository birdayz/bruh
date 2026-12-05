#![cfg(unix)]
//! The whole stack, driven against a browser that is not one.
//!
//! A `TcpListener` speaking the server side of RFC 6455 and WebDriver BiDi,
//! plus a shell script standing in for Firefox: it announces a BiDi port on
//! stderr the way Firefox does, then sleeps. Between them they exercise every
//! layer — process launch, port discovery, the frame codec, the actor, the tool
//! — with nothing installed and nothing off this machine.
//!
//! Loopback is not "the network" in the sense `AGENTS.md` forbids: there is no
//! server here but the one three lines above the assertion, and no fixture can
//! record a click.
//!
//! What this cannot prove is that Firefox agrees with the shapes asserted here.
//! That is `tests/firefox.rs`, which needs a real one.

use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A real 1x1 PNG, so the base64 decode, the file write and the IHDR parse are
/// all the real ones.
const PNG_1X1: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNgYAAAAAMAAWgmWQ0AAAAASUVORK5CYII=";

// ---------------------------------------------------------------- the fake

struct Behaviour {
    url: String,
    title: String,
    page_text: String,
    /// `None` makes `captureScreenshot` fail.
    screenshot: Option<String>,
    /// Answer this method with a BiDi error.
    error_on: Option<String>,
    /// Answer this method with a BiDi error exactly once, then behave.
    error_once_on: Option<String>,
    /// The BiDi error code those two report.
    error_kind: String,
    /// Extra top-level contexts `getTree` reports, after the first.
    extra_tabs: Vec<String>,
    /// Replaces the context list entirely, for a tab that went away.
    contexts: Vec<String>,
    /// `getTree` reports nothing at all, as a browser being torn down does.
    empty_tree: bool,
    /// Report `document.readyState` as loading this many times before
    /// answering `complete`, the way a click that navigates behaves.
    loading_for: usize,
    /// What `elementFromPoint` reports, if anything.
    element_at: Option<String>,
    /// The lines a page read returns.
    page_elements: Vec<String>,
    /// Distinct operation data makes wrong-tab reads observable, independent
    /// of the auxiliary location evaluation during result construction.
    tab_elements: HashMap<String, Vec<String>>,
    tab_evals: HashMap<String, String>,
    tab_locations: HashMap<String, (String, String)>,
    /// The `RemoteValue` a caller's script evaluates to, by exact expression.
    eval_results: HashMap<String, Value>,
    /// Where a ref resolves to: point, description, and what covers it.
    ref_at: (i64, i64, String, Option<String>),
    /// Set to make every ref resolve as gone.
    ref_gone: Option<String>,
    /// Every ref resolves to a file input.
    ref_is_file: bool,
    /// The text control is a password field.
    secret_field: bool,
    /// Make a form fill fail at this field, having done the ones before it.
    fill_fails_at: Option<usize>,
    form_sets: usize,
    form_replace: bool,
    /// The text a replacing `form_input` is told to type.
    replace_text: String,
    /// Report the focused control as an `<input>`, which cannot hold a newline.
    single_line_field: bool,
    /// Report the focused control as `contentEditable`, normalizing NBSP/CRLF and trimming.
    content_editable_field: bool,
    text_value: String,
    select_all_text: bool,
    drop_text_input: bool,
    /// Where the scroller under the pointer stands. Advanced by a wheel unless
    /// `wheel_is_eaten`, and by a direct scroll always, up to `scroll_max`.
    scroll_top: i64,
    scroll_max: i64,
    wheel_is_eaten: bool,
    /// A cross-origin frame covering the viewport: its child context id and the
    /// label its parent gives it. The wheel then lands in the frame, and
    /// `frame_top` moves instead of `scroll_top`.
    frame: Option<(String, String)>,
    /// Native focus is in this cross-origin frame, rather than the top page.
    focus_in_frame: bool,
    frame_top: i64,
    frame_max: i64,
    frame_text: String,
    /// Evaluating anything in the frame's context fails, as it would if the
    /// browser refused to target it.
    frame_unreadable: bool,
    /// `input.performActions` aimed at the frame's context is refused.
    frame_refuses_input: bool,
    /// The frame shares the tab's process, as a cross-origin frame from the
    /// same site does: a pointer sent to the tab reaches its document. Else it
    /// is in a process of its own, and only input sent to it arrives.
    frame_in_process: bool,
    /// The tool's pointer probe is listening in the frame, and whether it has
    /// heard a pointer since it was installed or last asked.
    probe_listening: bool,
    probe_heard: bool,
    /// The ref'd file input lives in this same-origin frame's context, not the
    /// tab's. The protocol resolves an element only in the context owning it.
    file_in_frame: Option<String>,
    /// Return different pixels on each capture, which is what a live page does.
    /// Set false to hold the page still and exercise the identical-frame path.
    vary_shots: bool,
    /// How many captures have been answered, so each can differ.
    shots: usize,
    /// Drop the socket when this method arrives, without answering.
    hang_up_on: Option<String>,
    /// Split every reply across two frames.
    fragment: bool,
    /// Events to push before the next reply. Console entries are dropped, as
    /// Firefox never produces them, until the session subscribes to them.
    events: Vec<Value>,
    console_subscribed: bool,
    /// Withhold only readiness evaluations; later protocol reads still answer.
    stall_readiness: bool,
    /// Model endless legacy DOM churn by withholding a standalone settle
    /// evaluation; readiness observations remain independently controllable.
    stall_legacy_settle: bool,
    legacy_settle_seen: Option<Arc<tokio::sync::Notify>>,
    stall_legacy_arm: bool,
    legacy_arm_seen: Option<Arc<tokio::sync::Notify>>,
    /// Withhold only the legacy document.readyState question after input.
    stall_load_observation: bool,
    load_observation_seen: Option<Arc<tokio::sync::Notify>>,
    readiness_seen: Option<Arc<tokio::sync::Notify>>,
    readiness_unmatched_for: usize,
    /// Controlled observations consumed by navigation-readiness regressions.
    readiness_samples: std::collections::VecDeque<Value>,
    /// Hold navigation's reply until the test explicitly releases it.
    navigation_seen: Option<Arc<tokio::sync::Notify>>,
    navigation_reply_gate: Option<Arc<tokio::sync::Notify>>,
    /// Pause native input after target resolution, before its response.
    input_seen: Option<Arc<tokio::sync::Notify>>,
    input_reply_gate: Option<Arc<tokio::sync::Notify>>,
    /// Simulated client window chrome `(dw, dh)` and current inner `(w, h)`.
    window_chrome: Option<(u32, u32)>,
    window_inner: (u32, u32),
    window_locked: bool,
}

impl Default for Behaviour {
    fn default() -> Self {
        Behaviour {
            url: "about:blank".into(),
            title: "nothing yet".into(),
            page_text: "the page, as text".into(),
            screenshot: Some(PNG_1X1.into()),
            error_on: None,
            error_once_on: None,
            error_kind: "unsupported operation".into(),
            extra_tabs: Vec::new(),
            contexts: Vec::new(),
            empty_tree: false,
            loading_for: 0,
            element_at: None,
            page_elements: vec![
                "button \"Save\" [ref_0]".into(),
                "textbox \"Search\" [ref_1]".into(),
            ],
            tab_elements: HashMap::new(),
            tab_evals: HashMap::new(),
            tab_locations: HashMap::new(),
            eval_results: HashMap::new(),
            ref_at: (100, 200, "button \"Save\"".into(), None),
            ref_gone: None,
            ref_is_file: false,
            secret_field: false,
            fill_fails_at: None,
            form_sets: 0,
            form_replace: false,
            replace_text: "Martin".into(),
            single_line_field: false,
            content_editable_field: false,
            text_value: String::new(),
            select_all_text: false,
            drop_text_input: false,
            scroll_top: 0,
            scroll_max: 2000,
            wheel_is_eaten: false,
            frame: None,
            focus_in_frame: false,
            frame_top: 0,
            frame_max: 3000,
            frame_text: "words from inside the frame".into(),
            frame_unreadable: false,
            frame_refuses_input: false,
            frame_in_process: false,
            probe_listening: false,
            probe_heard: false,
            file_in_frame: None,
            vary_shots: true,
            shots: 0,
            hang_up_on: None,
            fragment: false,
            events: Vec::new(),
            console_subscribed: false,
            stall_readiness: false,
            stall_legacy_settle: false,
            legacy_settle_seen: None,
            stall_legacy_arm: false,
            legacy_arm_seen: None,
            stall_load_observation: false,
            load_observation_seen: None,
            readiness_seen: None,
            readiness_unmatched_for: 0,
            readiness_samples: std::collections::VecDeque::new(),
            navigation_seen: None,
            navigation_reply_gate: None,
            input_seen: None,
            input_reply_gate: None,
            window_chrome: None,
            window_inner: (1024, 600),
            window_locked: false,
        }
    }
}

struct Fake {
    dir: tempfile::TempDir,
    firefox: PathBuf,
    seen: Arc<Mutex<Vec<Value>>>,
    behaviour: Arc<Mutex<Behaviour>>,
    /// How many times anything connected. One browser, however many calls.
    connections: Arc<AtomicUsize>,
}

impl Fake {
    async fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();

        let dir = tempfile::tempdir().unwrap();
        // The stand-in reads this rather than being rewritten per test — see
        // `fake_firefox` for why that matters.
        std::fs::write(dir.path().join("port"), port.to_string()).unwrap();

        let fake = Fake {
            dir,
            firefox: fake_firefox().to_path_buf(),
            seen: Arc::new(Mutex::new(Vec::new())),
            behaviour: Arc::new(Mutex::new(Behaviour::default())),
            connections: Arc::new(AtomicUsize::new(0)),
        };

        let (seen, behaviour, connections) = (
            fake.seen.clone(),
            fake.behaviour.clone(),
            fake.connections.clone(),
        );
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                connections.fetch_add(1, Ordering::SeqCst);
                let (seen, behaviour) = (seen.clone(), behaviour.clone());
                tokio::spawn(async move { talk(sock, seen, behaviour).await });
            }
        });

        fake
    }

    fn browser(&self) -> Browser {
        Browser::at(self.firefox.clone())
            .with_profile(self.dir.path().join("profile"))
            .with_shots_in(self.dir.path().join("shots"))
            .with_viewport(1280, 800)
            .with_headless(true)
    }

    fn tweak(&self, f: impl FnOnce(&mut Behaviour)) {
        f(&mut self.behaviour.lock().unwrap());
    }

    fn methods(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|c| c["method"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn count_of(&self, method: &str) -> usize {
        self.methods().iter().filter(|m| *m == method).count()
    }

    /// The params of every call to one method, in order.
    fn params_of(&self, method: &str) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c["method"] == method)
            .map(|c| c["params"].clone())
            .collect()
    }

    fn last_params(&self, method: &str) -> Value {
        self.params_of(method)
            .pop()
            .unwrap_or_else(|| panic!("no {method} was ever sent; saw {:?}", self.methods()))
    }

    fn pidfile(&self) -> PathBuf {
        self.launched_profile().join("bruh.pid")
    }

    fn launched_profile(&self) -> PathBuf {
        std::fs::read_to_string(self.dir.path().join("launched-profile"))
            .unwrap()
            .into()
    }

    fn launched_headless(&self) -> bool {
        std::fs::read_to_string(self.dir.path().join("headless")).unwrap() == "1"
    }
}

/// Firefox's stand-in: announces a BiDi port on stderr, then sleeps.
///
/// Written **once per test binary**, not once per test, and that is not an
/// optimisation. A fork inherits the writing thread's file descriptors, so a
/// script being written while another test forks leaves a child holding a write
/// handle to it — and `execve` on a file open for writing fails with `ETXTBSY`.
/// Twenty-three tests writing twenty-three scripts hit that race regularly.
/// One script, published through a `OnceLock` after its handle is closed,
/// cannot: nothing can fork for it before the write has finished.
///
/// The port therefore cannot be baked in, so the script reads it out of the
/// profile's parent directory — the profile path is the one per-test value it
/// is handed.
fn fake_firefox() -> &'static std::path::Path {
    // `--profile` is scanned for rather than positional: this should keep
    // working if the launch arguments are ever reordered, and say so clearly if
    // the harness forgets the port file.
    const BODY: &str = r#"#!/bin/sh
profile=""
headless=0
while [ $# -gt 0 ]; do
  case "$1" in
    --profile) profile="$2"; shift 2 ;;
    --headless) headless=1; shift ;;
    *) shift ;;
  esac
done
printf %s "$headless" > "$profile/../headless"
printf %s "$profile" > "$profile/../launched-profile"
if [ -f "$profile/../silent" ]; then
  exec sleep 300
fi
port=$(cat "$profile/../port" 2>/dev/null)
if [ -z "$port" ]; then
  echo "fake firefox: no port file beside $profile" >&2
  exit 9
fi
echo "1761000000000	RemoteAgent	WebDriver BiDi listening on ws://127.0.0.1:$port" >&2
exec sleep 300
"#;

    static SCRIPT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    SCRIPT.get_or_init(|| {
        // Cargo's own scratch directory for this test target: a stable path, no
        // litter in /tmp, and shared by every test in the binary.
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fake-firefox");
        // Rewriting an identical script would reopen it for writing for no
        // reason, which is the one thing this function exists to avoid.
        if std::fs::read_to_string(&path).ok().as_deref() != Some(BODY) {
            std::fs::write(&path, BODY).expect("write the stand-in");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("make the stand-in executable");
        }
        path
    })
}

/// One connection: handshake, then answer commands until it closes.
async fn talk(mut sock: TcpStream, seen: Arc<Mutex<Vec<Value>>>, behaviour: Arc<Mutex<Behaviour>>) {
    if upgrade(&mut sock).await.is_err() {
        return;
    }
    while let Ok(Some(text)) = read_message(&mut sock).await {
        let Ok(cmd) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        seen.lock().unwrap().push(cmd.clone());
        let method = cmd["method"].as_str().unwrap_or_default().to_string();

        // The lock is never held across an await: this is a fake, but a
        // deadlocking fake fails the suite just as thoroughly.
        let (reply, events, fragment, stall, observed, reply_gate) = {
            let mut b = behaviour.lock().unwrap();
            if b.hang_up_on.as_deref() == Some(method.as_str()) {
                return;
            }
            let readiness = method == "script.evaluate"
                && cmd["params"]["expression"]
                    .as_str()
                    .is_some_and(|expr| expr.contains("const __bruhReadiness = true"));
            let legacy_settle = method == "script.evaluate"
                && !readiness
                && cmd["params"]["expression"]
                    .as_str()
                    .is_some_and(|expression| {
                        expression.contains("const watch = globalThis.__bruhDomWatch")
                    });
            let legacy_arm = method == "script.evaluate"
                && !readiness
                && cmd["params"]["expression"]
                    .as_str()
                    .is_some_and(|expression| {
                        expression.contains("const old = globalThis.__bruhDomWatch")
                    });
            let load_observation =
                method == "script.evaluate" && cmd["params"]["expression"] == "document.readyState";
            let observed = if legacy_arm {
                b.legacy_arm_seen.clone()
            } else if legacy_settle {
                b.legacy_settle_seen.clone()
            } else if load_observation {
                b.load_observation_seen.clone()
            } else if readiness {
                b.readiness_seen.clone()
            } else if method == "browsingContext.navigate" {
                b.navigation_seen.clone()
            } else if method == "input.performActions" {
                b.input_seen.clone()
            } else {
                None
            };
            let gate = match method.as_str() {
                "browsingContext.navigate" => b.navigation_reply_gate.clone(),
                "input.performActions" => b.input_reply_gate.clone(),
                _ => None,
            };
            if method == "session.subscribe"
                && cmd["params"]["events"]
                    .as_array()
                    .is_some_and(|events| events.iter().any(|e| e == "log.entryAdded"))
            {
                b.console_subscribed = true;
            }
            let reply = answer(&method, &cmd, &mut b);
            let events = deliverable(&mut b);
            (
                reply,
                events,
                b.fragment,
                (readiness && b.stall_readiness)
                    || (legacy_settle && b.stall_legacy_settle)
                    || (legacy_arm && b.stall_legacy_arm)
                    || (load_observation && b.stall_load_observation),
                observed,
                gate,
            )
        };

        // Unsolicited, and deliberately interleaved with a command in flight.
        for event in events {
            if write_message(&mut sock, &event.to_string(), false)
                .await
                .is_err()
            {
                return;
            }
        }
        if let Some(observed) = observed {
            observed.notify_one();
        }
        if stall {
            continue;
        }
        if let Some(gate) = reply_gate {
            gate.notified().await;
            // A gated command may lose its context while in flight. Deliver
            // events queued by the test during that interval before its reply.
            let events = deliverable(&mut behaviour.lock().unwrap());
            for event in events {
                if write_message(&mut sock, &event.to_string(), false)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        if write_message(&mut sock, &reply.to_string(), fragment)
            .await
            .is_err()
        {
            return;
        }
    }
}

/// The queued events Firefox would send now.
fn deliverable(b: &mut Behaviour) -> Vec<Value> {
    let subscribed = b.console_subscribed;
    std::mem::take(&mut b.events)
        .into_iter()
        .filter(|event| subscribed || event["method"] != "log.entryAdded")
        .collect()
}

fn answer(method: &str, cmd: &Value, b: &mut Behaviour) -> Value {
    let id = cmd["id"].as_u64().unwrap_or(0);
    let fail = |error: &str, message: String| json!({ "type": "error", "id": id, "error": error, "message": message });
    if b.error_on.as_deref() == Some(method) {
        return fail(&b.error_kind.clone(), format!("{method} refused"));
    }
    if b.error_once_on.as_deref() == Some(method) {
        b.error_once_on = None;
        return fail(&b.error_kind.clone(), format!("{method} refused once"));
    }

    let string = |s: &str| json!({ "type": "success", "result": { "type": "string", "value": s } });

    let result = match method {
        "session.new" => json!({ "sessionId": "s1", "capabilities": {} }),
        "session.subscribe" => json!({}),
        "browsingContext.getTree" => {
            let mut contexts = Vec::new();
            if b.empty_tree {
                // nothing
            } else if b.contexts.is_empty() {
                contexts.push(json!({ "context": "tab-1", "url": b.url, "children": [] }));
                for (at, url) in b.extra_tabs.iter().enumerate() {
                    contexts.push(json!({
                        "context": format!("tab-{}", at + 2),
                        "url": url,
                        "children": [],
                    }));
                }
            } else {
                for id in &b.contexts {
                    contexts.push(json!({ "context": id, "url": b.url, "children": [] }));
                }
            }
            json!({ "contexts": contexts })
        }
        "browsingContext.setViewport" => json!({}),
        "browser.getClientWindows" => {
            if let Some((dw, dh)) = b.window_chrome {
                json!({ "clientWindows": [{
                    "active": true,
                    "clientWindow": "win-1",
                    "width": b.window_inner.0 + dw,
                    "height": b.window_inner.1 + dh,
                    "state": "normal",
                    "x": 0,
                    "y": 0,
                }] })
            } else {
                json!({})
            }
        }
        "browser.setClientWindowState" => {
            if let Some((dw, dh)) = b.window_chrome {
                if !b.window_locked {
                    let w = cmd["params"]["width"].as_u64().unwrap_or(0) as u32;
                    let h = cmd["params"]["height"].as_u64().unwrap_or(0) as u32;
                    b.window_inner = (w.saturating_sub(dw), h.saturating_sub(dh));
                }
                json!({
                    "active": true,
                    "clientWindow": "win-1",
                    "width": b.window_inner.0 + dw,
                    "height": b.window_inner.1 + dh,
                    "state": "normal",
                    "x": 0,
                    "y": 0,
                })
            } else {
                json!({})
            }
        }
        "browsingContext.navigate" => {
            b.url = cmd["params"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            b.title = "a loaded page".into();
            json!({ "navigation": "nav-1", "url": b.url })
        }
        "browsingContext.reload" => json!({ "navigation": "nav-2", "url": b.url }),
        "browsingContext.traverseHistory" => json!({}),
        "browsingContext.captureScreenshot" => match b.screenshot.clone() {
            Some(data) => {
                b.shots += 1;
                // Varied before encoding, not after: base64 padding is not a
                // place to append. The trailing zeros are junk the PNG header
                // parser never reads, which is all this needs to be a
                // *different* image.
                let data = if b.vary_shots {
                    let mut bytes = base64_decode(&data);
                    bytes.extend(std::iter::repeat_n(0u8, b.shots));
                    base64_encode(&bytes)
                } else {
                    data
                };
                json!({ "data": data })
            }
            None => return fail("unable to capture screen", "no surface".into()),
        },
        "input.performActions"
            if b.frame_refuses_input
                && b.frame.as_ref().map(|(c, _)| c.as_str())
                    == cmd["params"]["context"].as_str() =>
        {
            return fail("invalid argument", "not a top-level context".into());
        }
        "input.performActions" => {
            let sources = cmd["params"]["actions"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            // As in Firefox: a pointer sent to the tab is hit-tested into a
            // frame in the tab's process, and stops at the `<iframe>` of one
            // in another.
            let moved = sources
                .iter()
                .filter(|s| s["type"] == "pointer")
                .flat_map(|s| s["actions"].as_array().cloned().unwrap_or_default())
                .any(|a| a["type"] == "pointerMove");
            if moved
                && b.frame.is_some()
                && b.frame_in_process
                && b.probe_listening
                && cmd["params"]["context"] == "tab-1"
            {
                b.probe_heard = true;
            }
            if let Some(wheel) = sources.iter().find(|s| s["type"] == "wheel")
                && !b.wheel_is_eaten
            {
                let dy = wheel["actions"][0]["deltaY"].as_i64().unwrap_or(0);
                // As in Firefox: a wheel sent to the tab over a cross-origin
                // frame reaches nothing; sent to the frame's context, it
                // scrolls the frame.
                let context = cmd["params"]["context"].as_str().unwrap_or_default();
                match &b.frame {
                    Some((frame, _)) if frame == context => {
                        b.frame_top = (b.frame_top + dy).clamp(0, b.frame_max);
                    }
                    Some(_) => {}
                    None => b.scroll_top = (b.scroll_top + dy).clamp(0, b.scroll_max),
                }
            }
            if !b.drop_text_input {
                let typed: String = cmd["params"]["actions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|source| source["actions"].as_array().into_iter().flatten())
                    .filter(|action| action["type"] == "keyDown")
                    .filter_map(|action| action["value"].as_str())
                    // Enter inserts a line, as it does in a textarea. Every
                    // other special key leaves no text behind.
                    .map(|value| if value == "\u{E007}" { "\n" } else { value })
                    .filter(|value| {
                        !value
                            .chars()
                            .next()
                            .is_some_and(|c| ('\u{E000}'..='\u{F8FF}').contains(&c))
                    })
                    .collect();
                if !typed.is_empty() {
                    if b.select_all_text {
                        b.text_value = typed;
                        b.select_all_text = false;
                    } else {
                        b.text_value.push_str(&typed);
                    }
                }
            }
            json!({})
        }
        "script.evaluate" => {
            let expr = cmd["params"]["expression"].as_str().unwrap_or_default();
            let target = cmd["params"]["target"]["context"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let remote = |v: Value| json!({ "type": "success", "result": v });
            let window = |ctx: &str| json!({ "type": "window", "value": { "context": ctx } });
            let in_frame = b.frame.as_ref().is_some_and(|(ctx, _)| *ctx == target);
            // Order matters: the resolve script contains all three markers.
            if let Some(value) = b.eval_results.get(expr) {
                remote(value.clone())
            } else if expr
                == "[Math.max(0, outerWidth - innerWidth), Math.max(0, outerHeight - innerHeight), innerWidth, innerHeight]"
                && let Some((dw, dh)) = b.window_chrome
            {
                remote(json!({ "type": "array", "value": [
                    { "type": "number", "value": dw },
                    { "type": "number", "value": dh },
                    { "type": "number", "value": b.window_inner.0 },
                    { "type": "number", "value": b.window_inner.1 },
                ] }))
            } else if in_frame && b.frame_unreadable {
                return json!({
                    "type": "error", "id": id, "error": "no such frame",
                    "message": "the frame refused",
                });
            } else if in_frame && expr.contains("__bruhPointerProbe") {
                let answer = if expr.contains("addEventListener") {
                    b.probe_listening = true;
                    b.probe_heard = false;
                    true
                } else if expr.contains("delete globalThis.__bruhPointerProbe") {
                    b.probe_listening = false;
                    true
                } else {
                    std::mem::take(&mut b.probe_heard)
                };
                remote(json!({ "type": "boolean", "value": answer }))
            } else if expr.contains("return [el, el.ownerDocument.defaultView]") {
                let owner = b.file_in_frame.clone().unwrap_or_else(|| target.clone());
                remote(json!({ "type": "array", "value": [
                    { "type": "node", "sharedId": "node-1", "value": { "nodeType": 1, "localName": "input" } },
                    window(&owner),
                ]}))
            } else if expr.contains("the file input was replaced by the page") {
                string(&json!({ "set": "id.jpg" }).to_string())
            } else if expr.contains("crossFrameAt(") {
                // The frame covers the top page's viewport, behind an 8px
                // border; the child sees the point that far up and left.
                match (&b.frame, target == "tab-1") {
                    (Some((ctx, label)), true) => {
                        let arg = |n: usize| -> i64 {
                            expr.split("crossFrameAt(")
                                .last()
                                .and_then(|t| t.split(')').next())
                                .and_then(|t| t.split(',').nth(n))
                                .and_then(|t| t.trim().parse().ok())
                                .unwrap_or(0)
                        };
                        remote(json!({ "type": "array", "value": [
                            window(ctx),
                            { "type": "number", "value": arg(0) - 8 },
                            { "type": "number", "value": arg(1) - 8 },
                            { "type": "string", "value": label },
                        ]}))
                    }
                    _ => remote(json!({ "type": "null" })),
                }
            } else if expr.contains("crossFrames(") {
                match (&b.frame, target == "tab-1") {
                    (Some((ctx, label)), true) => remote(json!({ "type": "array", "value": [
                        { "type": "array", "value": [
                            window(ctx), { "type": "string", "value": label },
                        ]},
                    ]})),
                    _ => remote(json!({ "type": "array", "value": [] })),
                }
            } else if in_frame && expr.contains("scrollerAt(") {
                if expr.contains("scrollBy(") {
                    let dy: i64 = expr
                        .split("scrollBy({ left: ")
                        .nth(1)
                        .and_then(|t| t.split("top: ").nth(1))
                        .and_then(|t| t.split(',').next())
                        .and_then(|n| n.trim().parse().ok())
                        .unwrap_or(0);
                    b.frame_top = (b.frame_top + dy).clamp(0, b.frame_max);
                }
                string(
                    &json!({
                        "what": "the page", "top": b.frame_top, "left": 0,
                        "maxTop": b.frame_max, "maxLeft": 0,
                    })
                    .to_string(),
                )
            } else if expr.contains("const __bruhReadiness = true") {
                if let Some(mut sample) = b.readiness_samples.pop_front() {
                    if let Some(elements) = sample
                        .as_object_mut()
                        .and_then(|sample| sample.remove("elements"))
                    {
                        b.page_elements =
                            serde_json::from_value(elements).expect("fixture element lines");
                    }
                    return json!({ "type": "success", "id": id,
                        "result": string(&sample.to_string()) });
                }
                let state = if b.loading_for > 0 {
                    b.loading_for -= 1;
                    "loading"
                } else {
                    "interactive"
                };
                let matched = b.readiness_unmatched_for == 0;
                b.readiness_unmatched_for = b.readiness_unmatched_for.saturating_sub(1);
                string(
                    &json!({
                        "url": b.url, "ready_state": state,
                        "content": !b.page_text.is_empty() || !b.page_elements.is_empty(),
                        "busy": false, "redirect": false, "matched": matched,
                        "quiet_ms": 10000, "age_ms": 10000,
                    })
                    .to_string(),
                )
            } else if in_frame && expr.contains("innerText") {
                string(&b.frame_text)
            } else if expr.contains("__bruhDomWatch") {
                // JavaScript timing is Firefox's job. The fake proves that the
                // watcher is called in the right place without sleeping every
                // driven test for the real page's quiet period.
                string(if expr.contains("const old = globalThis.__bruhDomWatch") {
                    "armed"
                } else {
                    "settled"
                })
            } else if expr.contains("__bruhRefs") && expr.contains("elementFromPoint") {
                match &b.ref_gone {
                    Some(why) => string(&json!({ "gone": why }).to_string()),
                    None => {
                        let (x, y, what, by) = b.ref_at.clone();
                        string(
                            &json!({
                                "x": x, "y": y, "what": what,
                                "covered": by.is_some(), "by": by, "file": b.ref_is_file,
                            })
                            .to_string(),
                        )
                    }
                }
            } else if expr.contains("return 'ref_' + namespace + '_' + index") {
                match (&b.frame, b.focus_in_frame && target == "tab-1") {
                    (Some((ctx, label)), true) => remote(json!({ "type": "array", "value": [
                        window(ctx),
                        { "type": "number", "value": 0 },
                        { "type": "number", "value": 0 },
                        { "type": "string", "value": label },
                    ]})),
                    _ => string("ref_0"),
                }
            } else if expr.contains("__bruhRefs") && expr.contains("const all = ") {
                let elements = b.tab_elements.get(&target).unwrap_or(&b.page_elements);
                let mut listed = json!({ "lines": elements, "blocked": 0, "more": 0 });
                if expr.contains("const snapshot = true") {
                    listed["truncated"] = json!(false);
                    listed["next_cursor"] = Value::Null;
                }
                string(&listed.to_string())
            } else if expr.contains("for (const [i, v] of") {
                // A batched fill: answer per field, stopping where told to.
                let mut out = Vec::new();
                for (n, _) in expr.match_indices("[").enumerate().take(0) {
                    let _ = n;
                }
                let refs: Vec<u64> = expr
                    .split("of [[")
                    .nth(1)
                    .unwrap_or_default()
                    .split(']')
                    .filter_map(|piece| {
                        piece
                            .trim_start_matches([',', ' ', '['])
                            .split(',')
                            .next()
                            .and_then(|n| n.trim().parse().ok())
                    })
                    .collect();
                for (at, r) in refs.iter().enumerate() {
                    if b.fill_fails_at == Some(at) {
                        out.push(json!({ "ref": r, "gone": "no longer in the page" }));
                        break;
                    }
                    out.push(json!({ "ref": r, "set": "filled" }));
                }
                string(&json!({ "fields": out }).to_string())
            } else if expr.contains("edited element was replaced") {
                let value = if b.content_editable_field {
                    b.text_value
                        .replace("\r\n", "\n")
                        .replace('\u{00a0}', " ")
                        .trim()
                        .to_string()
                } else {
                    b.text_value.clone()
                };
                string(
                    &json!({
                        "value": value,
                        "secret": b.secret_field,
                        "contentEditable": b.content_editable_field,
                    })
                    .to_string(),
                )
            } else if expr.contains("const singleLine = tag === 'input';") {
                if expr.contains("el.select()") {
                    b.select_all_text = true;
                } else if expr.contains("range.collapse(false)") {
                    b.select_all_text = false;
                }
                match &b.ref_gone {
                    Some(why) => string(&json!({ "gone": why }).to_string()),
                    None => {
                        let value = if b.content_editable_field {
                            b.text_value
                                .replace("\r\n", "\n")
                                .replace('\u{00a0}', " ")
                                .trim()
                                .to_string()
                        } else {
                            b.text_value.clone()
                        };
                        string(
                            &json!({ "value": value, "singleLine": b.single_line_field })
                                .to_string(),
                        )
                    }
                }
            } else if expr.contains("dispatchEvent") && b.ref_is_file {
                string(&json!({ "file": true, "multiple": false }).to_string())
            } else if expr.contains("dispatchEvent") {
                let at = b.form_sets;
                b.form_sets += 1;
                if b.fill_fails_at == Some(at) {
                    string(&json!({ "gone": "no longer in the page" }).to_string())
                } else if b.form_replace {
                    string(&json!({ "replace": b.replace_text }).to_string())
                } else {
                    match &b.ref_gone {
                        Some(why) => string(&json!({ "gone": why }).to_string()),
                        None => string(&json!({ "set": "filled" }).to_string()),
                    }
                }
            } else if expr.contains("scrollerAt(") {
                if expr.contains("scrollBy(") {
                    let dy: i64 = expr
                        .split("scrollBy({ left: ")
                        .nth(1)
                        .and_then(|t| t.split("top: ").nth(1))
                        .and_then(|t| t.split(',').next())
                        .and_then(|n| n.trim().parse().ok())
                        .unwrap_or(0);
                    b.scroll_top = (b.scroll_top + dy).clamp(0, b.scroll_max);
                }
                string(
                    &json!({
                        "what": "the page", "top": b.scroll_top, "left": 0,
                        "maxTop": b.scroll_max, "maxLeft": 0,
                    })
                    .to_string(),
                )
            } else if expr.contains("scrollIntoView") {
                string(&json!({ "set": "scrolled it into view" }).to_string())
            } else if expr.contains("elementFromPoint") {
                string(b.element_at.clone().unwrap_or_default().as_str())
            } else if expr.contains("readyState") {
                // A real page answers `loading` until it has finished, and the
                // tool is supposed to keep asking.
                if b.loading_for > 0 {
                    b.loading_for -= 1;
                    string("loading")
                } else {
                    string("complete")
                }
            } else if expr == "window.__tabTargetProbe" {
                string(
                    b.tab_evals
                        .get(&target)
                        .map(String::as_str)
                        .unwrap_or("unconfigured tab"),
                )
            } else if expr.contains("location.href") {
                let (url, title) = b
                    .tab_locations
                    .get(&target)
                    .cloned()
                    .unwrap_or_else(|| (b.url.clone(), b.title.clone()));
                return json!({
                    "type": "success", "id": id,
                    "result": string(&json!([url, title]).to_string()),
                });
            } else if expr.contains("innerText") {
                string(&b.page_text)
            } else if expr.contains("nope") {
                json!({
                    "type": "exception",
                    "exceptionDetails": { "text": "ReferenceError: nope is not defined" },
                })
            } else {
                string(&format!("evaluated {expr}"))
            }
        }
        _ => json!({}),
    };
    json!({ "type": "success", "id": id, "result": result })
}

// ------------------------------------------------- the server half of RFC 6455

async fn upgrade(sock: &mut TcpStream) -> std::io::Result<()> {
    let mut request = Vec::new();
    let mut byte = [0u8; 1];
    while !request.ends_with(b"\r\n\r\n") {
        sock.read_exact(&mut byte).await?;
        request.push(byte[0]);
    }
    // The client does not verify the digest — see `ws.rs` on why — so this does
    // not compute one.
    sock.write_all(
        b"HTTP/1.1 101 Switching Protocols\r\n\
          Upgrade: websocket\r\n\
          Connection: Upgrade\r\n\
          Sec-WebSocket-Accept: fake\r\n\r\n",
    )
    .await
}

/// Read one client message. Client frames are masked, and a client that failed
/// to mask would be read as garbage here — which is the point of unmasking
/// rather than assuming.
async fn read_message(sock: &mut TcpStream) -> std::io::Result<Option<String>> {
    let mut whole = Vec::new();
    loop {
        let mut head = [0u8; 2];
        if sock.read_exact(&mut head).await.is_err() {
            return Ok(None);
        }
        let fin = head[0] & 0x80 != 0;
        let opcode = head[0] & 0x0f;
        let masked = head[1] & 0x80 != 0;
        let len = match head[1] & 0x7f {
            126 => {
                let mut b = [0u8; 2];
                sock.read_exact(&mut b).await?;
                u16::from_be_bytes(b) as usize
            }
            127 => {
                let mut b = [0u8; 8];
                sock.read_exact(&mut b).await?;
                u64::from_be_bytes(b) as usize
            }
            n => n as usize,
        };
        assert!(
            masked,
            "a client frame arrived unmasked, which servers reject"
        );
        let mut mask = [0u8; 4];
        sock.read_exact(&mut mask).await?;
        let mut payload = vec![0u8; len];
        sock.read_exact(&mut payload).await?;
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
        if opcode == 0x8 {
            return Ok(None);
        }
        whole.extend_from_slice(&payload);
        if fin {
            return Ok(Some(String::from_utf8_lossy(&whole).into_owned()));
        }
    }
}

async fn write_message(sock: &mut TcpStream, text: &str, fragment: bool) -> std::io::Result<()> {
    if !fragment || text.len() < 4 {
        return write_frame(sock, 0x1, true, text.as_bytes()).await;
    }
    // Split on a char boundary, so the client is the one that has to reassemble
    // rather than the one handed two valid halves.
    let mut at = text.len() / 2;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    write_frame(sock, 0x1, false, &text.as_bytes()[..at]).await?;
    write_frame(sock, 0x0, true, &text.as_bytes()[at..]).await
}

async fn write_frame(
    sock: &mut TcpStream,
    opcode: u8,
    fin: bool,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut frame = vec![if fin { 0x80 | opcode } else { opcode }];
    let n = payload.len();
    if n < 126 {
        frame.push(n as u8);
    } else if let Ok(short) = u16::try_from(n) {
        frame.push(126);
        frame.extend_from_slice(&short.to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(n as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    sock.write_all(&frame).await
}

// ---------------------------------------------------------------- helpers

fn ctx() -> ToolCtx {
    ToolCtx {
        cwd: PathBuf::from("."),
    }
}

/// Run an action and require it to have worked.
async fn ok(b: &Browser, args: Value) -> Done {
    let done = run(b, args.clone()).await;
    assert!(!done.is_error, "{args} failed:\n{}", done.text);
    done
}

/// Run an action and require it to have failed.
async fn err(b: &Browser, args: Value) -> Done {
    let done = run(b, args.clone()).await;
    assert!(
        done.is_error,
        "{args} unexpectedly succeeded:\n{}",
        done.text
    );
    done
}

async fn run(b: &Browser, args: Value) -> Done {
    match b.run(args, &ctx()).await {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("a browser action deferred, and none may"),
    }
}

// ---------------------------------------------------------------- the tests

/// The handshake, in order, and only once. Everything else depends on this.
#[tokio::test]
async fn a_session_starts_by_handshaking_subscribing_and_pinning_the_viewport() {
    let fake = Fake::start().await;
    let b = fake.browser().with_viewport(800, 600);

    ok(&b, json!({ "action": "screenshot" })).await;

    let opening: Vec<String> = fake.methods().into_iter().take(8).collect();
    assert_eq!(
        opening,
        [
            "session.new",
            "session.subscribe",
            "browsingContext.getTree",
            "browsingContext.create",
            "browsingContext.setViewport",
            "script.evaluate",
            "script.addPreloadScript",
            "script.evaluate",
        ]
    );
    // Each of these exists because not knowing wedges or misleads the session:
    // a tab the model cannot see, and a dialog that blocks every command until
    // something answers it. The console is not among them: while it is
    // recorded, Firefox runs the getters of every value a page logs.
    assert_eq!(
        fake.last_params("session.subscribe")["events"],
        json!([
            "browsingContext.contextCreated",
            "browsingContext.contextDestroyed",
            "browsingContext.userPromptOpened",
            "browsingContext.navigationStarted",
            "network.beforeRequestSent",
            "network.responseCompleted",
            "network.fetchError",
        ])
    );
    let viewport = fake.last_params("browsingContext.setViewport");
    assert_eq!(viewport["context"], "tab-1");
    assert_eq!(viewport["viewport"], Value::Null);
    // The one that makes a screenshot's pixels and a click's coordinates the
    // same space.
    assert_eq!(viewport["devicePixelRatio"], 1.0);
    let preload = fake.last_params("script.addPreloadScript");
    assert_eq!(preload.as_object().unwrap().len(), 1);
    let script = preload["functionDeclaration"].as_str().unwrap();
    assert!(script.contains("Navigator.prototype"));
    assert!(script.contains("webdriver"));
    let initial = fake
        .params_of("script.evaluate")
        .into_iter()
        .find(|p| p["target"]["sandbox"].is_null())
        .expect("main-world compatibility init");
    assert_eq!(initial["expression"], format!("({script})()"));
    assert_eq!(initial["target"], json!({ "context": "tab-1" }));
    ok(
        &b,
        json!({ "action": "navigate", "url": "https://example.test" }),
    )
    .await;
    assert_eq!(fake.count_of("script.addPreloadScript"), 1);
}

#[tokio::test]
async fn a_rejected_compatibility_preload_fails_before_navigation_and_can_retry() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.error_on = Some("script.addPreloadScript".into()));
    let b = fake.browser();
    let args = json!({ "action": "navigate", "url": "https://example.test" });
    let failed = err(&b, args.clone()).await;
    assert!(
        failed
            .text
            .contains("installing Firefox compatibility preload"),
        "{}",
        failed.text
    );
    assert_eq!(fake.count_of("browsingContext.navigate"), 0);
    fake.tweak(|b| b.error_on = None);
    ok(&b, args).await;
    assert_eq!(fake.count_of("session.new"), 2);
    assert_eq!(fake.count_of("script.addPreloadScript"), 2);
    assert_eq!(fake.count_of("browsingContext.navigate"), 1);
}

#[tokio::test]
async fn the_first_tool_call_chooses_headless_or_headful_until_close() {
    let fake = Fake::start().await;
    let b = fake.browser();

    ok(&b, json!({ "action": "screenshot", "headless": false })).await;
    assert!(!fake.launched_headless());
    ok(&b, json!({ "action": "text", "headless": false })).await;

    let refused = err(&b, json!({ "action": "text", "headless": true })).await;
    assert!(
        refused.text.contains("already running headful"),
        "{refused:?}"
    );
    assert!(refused.text.contains("close"), "{refused:?}");

    ok(&b, json!({ "action": "close" })).await;
    ok(&b, json!({ "action": "screenshot", "headless": true })).await;
    assert!(fake.launched_headless());
}

#[tokio::test]
async fn navigate_waits_for_the_page_and_reports_where_it_landed() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "navigate", "url": "example.com/x" })).await;

    let params = fake.last_params("browsingContext.navigate");
    assert_eq!(params["context"], "tab-1");
    // A bare host became a URL before it reached the browser.
    assert_eq!(params["url"], "https://example.com/x");
    // DOMContentLoaded is enough to begin bounded DOM readiness: ad resources
    // must not hold navigation to the full load event.
    assert_eq!(params["wait"], "interactive");
    assert!(done.text.contains("readiness: ready; timed_out: false"));

    assert!(
        done.text.contains("navigated to https://example.com/x"),
        "{}",
        done.text
    );
    assert!(
        done.text.contains("url: https://example.com/x"),
        "{}",
        done.text
    );
    assert!(done.text.contains("title: a loaded page"), "{}", done.text);
}

#[tokio::test]
async fn a_screenshot_reaches_the_model_and_the_disk_unchanged() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "screenshot" })).await;

    assert_eq!(
        fake.last_params("browsingContext.captureScreenshot")["origin"],
        "viewport"
    );
    assert_eq!(
        fake.last_params("browsingContext.captureScreenshot")["format"]["type"],
        "image/png"
    );

    // What the model gets.
    assert_eq!(done.images.len(), 1);
    assert_eq!(done.images[0].media_type, "image/png");
    // A real PNG, not a re-encoding of something else.
    assert!(
        base64_decode(&done.images[0].data).starts_with(b"\x89PNG\r\n\x1a\n"),
        "what reached the model is not a PNG"
    );

    // What the human gets: the same bytes, at the path the text names.
    let line = done
        .text
        .lines()
        .find_map(|l| l.strip_prefix("screenshot: "))
        .expect(&done.text);
    let path = PathBuf::from(line.split(" (").next().unwrap());
    assert!(path.starts_with(fake.dir.path().join("shots")), "{path:?}");
    let on_disk = std::fs::read(&path).expect("the screenshot was not written");
    assert_eq!(
        on_disk,
        base64_decode(&done.images[0].data),
        "the file is not the image the model was given"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    // Dimensions come from the PNG itself, not from the configured viewport.
    assert!(done.text.contains("(1x1)"), "{}", done.text);
}

#[tokio::test]
async fn a_click_arrives_as_a_move_then_a_press_then_a_release() {
    let fake = Fake::start().await;
    let b = fake.browser();

    ok(&b, json!({ "action": "click", "x": 412, "y": 318 })).await;

    let params = fake.last_params("input.performActions");
    assert_eq!(params["context"], "tab-1");
    let source = &params["actions"][0];
    assert_eq!(source["type"], "pointer");
    assert_eq!(source["parameters"]["pointerType"], "mouse");
    assert_eq!(
        source["actions"],
        json!([
            { "type": "pointerMove", "x": 412, "y": 318, "duration": 100 },
            { "type": "pointerDown", "button": 0 },
            { "type": "pause", "duration": 40 },
            { "type": "pointerUp", "button": 0 },
        ])
    );

    let calls = fake.seen.lock().unwrap();
    let armed = calls
        .iter()
        .position(|call| {
            call["params"]["expression"]
                .as_str()
                .is_some_and(|s| s.contains("const old = globalThis.__bruhDomWatch"))
        })
        .expect("DOM watcher was not armed");
    let clicked = calls
        .iter()
        .position(|call| call["method"] == "input.performActions")
        .expect("click was not sent");
    let settled = calls
        .iter()
        .rposition(|call| {
            call["params"]["expression"]
                .as_str()
                .is_some_and(|s| s.contains("const watch = globalThis.__bruhDomWatch"))
        })
        .expect("DOM stability was not awaited");
    let activated = calls
        .iter()
        .position(|call| call["method"] == "browsingContext.activate")
        .expect("tab was not activated");
    let focused = calls
        .iter()
        .position(|call| call["params"]["expression"] == "document.hasFocus() || window.focus()")
        .expect("page focus was not requested");
    assert!(
        armed < activated && activated < focused && focused < clicked && clicked < settled,
        "calls: {calls:?}"
    );
}

#[tokio::test]
async fn typing_and_chords_arrive_as_paired_key_events() {
    let fake = Fake::start().await;
    let b = fake.browser();

    ok(&b, json!({ "action": "type", "text": "hi" })).await;
    assert_eq!(
        fake.last_params("input.performActions")["actions"][0]["actions"],
        json!([
            { "type": "keyDown", "value": "h" },
            { "type": "pause", "duration": 20 },
            { "type": "keyUp", "value": "h" },
            { "type": "pause", "duration": 30 },
            { "type": "keyDown", "value": "i" },
            { "type": "pause", "duration": 20 },
            { "type": "keyUp", "value": "i" },
            { "type": "pause", "duration": 30 },
        ])
    );

    ok(
        &b,
        json!({ "action": "type", "ref": "ref_4", "text": "go" }),
    )
    .await;
    let targeted = fake.last_params("input.performActions");
    assert_eq!(targeted["actions"].as_array().unwrap().len(), 1);
    assert_eq!(targeted["actions"][0]["type"], "key");
    assert_eq!(targeted["actions"][0]["actions"][0]["value"], "g");

    ok(&b, json!({ "action": "key", "keys": "ctrl+shift+r" })).await;
    assert_eq!(
        fake.last_params("input.performActions")["actions"][0]["actions"],
        json!([
            { "type": "keyDown", "value": "\u{E009}" },
            { "type": "keyDown", "value": "\u{E008}" },
            { "type": "keyDown", "value": "r" },
            { "type": "pause", "duration": 20 },
            { "type": "keyUp", "value": "r" },
            { "type": "keyUp", "value": "\u{E008}" },
            { "type": "keyUp", "value": "\u{E009}" },
        ])
    );
}

#[tokio::test]
async fn chords_follow_native_focus_into_a_cross_origin_frame() {
    let fake = Fake::start().await;
    {
        let mut behaviour = fake.behaviour.lock().unwrap();
        behaviour.frame = Some(("focused-child".into(), "https://child.example".into()));
        behaviour.focus_in_frame = true;
    }
    let browser = fake.browser();
    for chord in ["ctrl+a", "Backspace"] {
        ok(
            &browser,
            json!({ "action": "key", "keys": chord, "screenshot": false }),
        )
        .await;
        assert_eq!(
            fake.last_params("input.performActions")["context"],
            "focused-child"
        );
    }
}

#[tokio::test]
async fn an_unreadable_focused_child_does_not_send_keys_to_the_top_page() {
    let fake = Fake::start().await;
    {
        let mut behaviour = fake.behaviour.lock().unwrap();
        behaviour.frame = Some(("focused-child".into(), "https://child.example".into()));
        behaviour.focus_in_frame = true;
        behaviour.frame_unreadable = true;
    }
    let browser = fake.browser();
    let done = err(
        &browser,
        json!({ "action": "key", "keys": "ctrl+a", "screenshot": false }),
    )
    .await;
    assert!(done.is_error, "{}", done.text);
    assert!(done.text.contains("no input was sent"), "{}", done.text);
    assert_eq!(fake.count_of("input.performActions"), 0);
}

#[tokio::test]
async fn unreadable_top_level_focus_does_not_guess_where_to_send_keys() {
    let fake = Fake::start().await;
    let browser = fake.browser();
    ok(
        &browser,
        json!({ "action": "navigate", "url": "https://fixture.example", "screenshot": false }),
    )
    .await;
    fake.behaviour.lock().unwrap().error_on = Some("script.evaluate".into());
    let done = err(
        &browser,
        json!({ "action": "key", "keys": "ctrl+a", "screenshot": false }),
    )
    .await;
    assert!(done.text.contains("no input was sent"), "{}", done.text);
    assert_eq!(fake.count_of("input.performActions"), 0);
}

#[tokio::test]
async fn unreferenced_typing_preserves_the_existing_selection() {
    let fake = Fake::start().await;
    {
        let mut behaviour = fake.behaviour.lock().unwrap();
        behaviour.text_value = "selected fixture".into();
        behaviour.select_all_text = true;
    }
    let browser = fake.browser();
    let done = ok(
        &browser,
        json!({ "action": "type", "text": "replacement", "screenshot": false }),
    )
    .await;
    assert!(
        done.text.contains("field now reads \"replacement\""),
        "{}",
        done.text
    );
    assert_eq!(fake.behaviour.lock().unwrap().text_value, "replacement");
}

#[tokio::test]
async fn a_scroll_lands_in_the_middle_of_the_viewport_by_default() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "scroll", "delta_y": 500 })).await;

    let source = &fake.last_params("input.performActions")["actions"][0];
    assert_eq!(source["type"], "wheel");
    assert_eq!(
        source["actions"][0],
        json!({ "type": "scroll", "x": 640, "y": 400, "deltaX": 0, "deltaY": 500 })
    );
    assert!(
        done.text.contains("the page is now at y=500"),
        "{}",
        done.text
    );
    // The wheel did the work, so nothing was scrolled behind its back.
    assert!(!done.text.contains("directly"), "{}", done.text);
}

/// An extension can eat wheel events — Tridactyl does, in a profile copied
/// from the user's — and a page that runs its own scrolling may ignore a
/// synthetic one. The intent was "move this by that much", which does not
/// need a wheel; and the result says which of the two happened.
#[tokio::test]
async fn a_wheel_that_moves_nothing_falls_back_to_scrolling_directly_and_says_so() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.wheel_is_eaten = true);
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "scroll", "delta_y": 500 })).await;

    assert!(
        done.text
            .contains("the wheel did not move the page, so it was scrolled directly; now at y=500"),
        "{}",
        done.text
    );
    // The wheel was still tried first: a page that handles it is the normal case.
    assert_eq!(fake.count_of("input.performActions"), 1);
}

/// At the end of the page a wheel moves nothing and neither does anything
/// else. That is not a failure to work around; it is the answer.
#[tokio::test]
async fn a_scroll_at_the_end_reports_the_edge_rather_than_a_failure() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.scroll_top = 2000;
        b.scroll_max = 2000;
    });
    let b = fake.browser();

    let down = ok(&b, json!({ "action": "scroll", "delta_y": 500 })).await;
    assert!(
        down.text
            .contains("the page did not move: already at the bottom"),
        "{}",
        down.text
    );

    fake.tweak(|b| b.scroll_top = 0);
    let up = ok(&b, json!({ "action": "scroll", "delta_y": -500 })).await;
    assert!(
        up.text
            .contains("the page did not move: already at the top"),
        "{}",
        up.text
    );
}

/// The calls that touched the pointer probe in the frame, as `install`,
/// `heard?` and `end`, in order.
fn probe_calls(fake: &Fake) -> Vec<(&'static str, Value)> {
    fake.params_of("script.evaluate")
        .into_iter()
        .filter_map(|p| {
            let e = p["expression"].as_str()?;
            if !e.contains("__bruhPointerProbe") {
                return None;
            }
            let what = if e.contains("addEventListener") {
                "install"
            } else if e.contains("delete globalThis.__bruhPointerProbe") {
                "end"
            } else {
                "heard?"
            };
            Some((what, p["target"]["context"].clone()))
        })
        .collect()
}

/// A cross-origin frame in the page's own process — one from the same site,
/// as payments.google.com is inside adsense.google.com — is reached by input
/// sent to the tab, exactly as a person's click reaches it. So that is where
/// the click goes, at the tab's point: sent to the frame's own context,
/// Firefox places it ignoring transforms above the frame, and under one the
/// click landed beside the frame while reporting success.
#[tokio::test]
async fn a_click_over_a_frame_the_tab_reaches_is_sent_to_the_tab() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.frame = Some(("frame-1".into(), "http://127.0.0.1:8001".into()));
        b.frame_in_process = true;
    });
    let b = fake.browser();

    ok(&b, json!({ "action": "click", "x": 412, "y": 318 })).await;

    let sent = fake.params_of("input.performActions");
    assert_eq!(sent.len(), 2, "{sent:#?}");
    // The probe: onto the point in the tab, from a pixel beside it.
    assert_eq!(sent[0]["context"], "tab-1");
    assert_eq!(
        sent[0]["actions"][0]["actions"],
        json!([
            { "type": "pointerMove", "x": 411, "y": 318, "duration": 0 },
            { "type": "pointerMove", "x": 412, "y": 318, "duration": 0 },
        ])
    );
    // The click: to the tab, at the tab's point, never into the frame.
    assert_eq!(sent[1]["context"], "tab-1");
    let click = &sent[1]["actions"][0]["actions"];
    assert_eq!(click[0]["x"], 412);
    assert_eq!(click[0]["y"], 318);
    assert_eq!(click[1]["type"], "pointerDown");
    // Listened for in the frame, asked once, and taken down again.
    assert_eq!(
        probe_calls(&fake),
        vec![
            ("install", json!("frame-1")),
            ("heard?", json!("frame-1")),
            ("end", json!("frame-1")),
        ]
    );
}

/// A frame in a process of its own never hears input sent to the tab — it
/// stops at the `<iframe>` element — so the click goes into the frame's own
/// context, at the point translated into it.
#[tokio::test]
async fn a_click_over_a_frame_the_tab_cannot_reach_is_sent_into_the_frame() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.frame = Some(("frame-1".into(), "https://pay.example".into())));
    let b = fake.browser();

    ok(&b, json!({ "action": "click", "x": 412, "y": 318 })).await;

    let sent = fake.params_of("input.performActions");
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert_eq!(sent[0]["context"], "tab-1");
    assert_eq!(sent[0]["actions"][0]["actions"][1]["x"], 412);
    assert_eq!(sent[1]["context"], "frame-1");
    let click = &sent[1]["actions"][0]["actions"];
    assert_eq!(click[0]["x"], 404);
    assert_eq!(click[0]["y"], 310);
    assert_eq!(click[1]["type"], "pointerDown");
    assert_eq!(
        probe_calls(&fake),
        vec![
            ("install", json!("frame-1")),
            ("heard?", json!("frame-1")),
            ("end", json!("frame-1")),
        ]
    );
}

/// A frame that will not run the probe cannot answer the question, and gets
/// the click in its own context as before — without a stray probe move.
#[tokio::test]
async fn a_frame_that_cannot_be_listened_to_is_clicked_in_its_own_context() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.frame = Some(("frame-1".into(), "https://pay.example".into()));
        b.frame_in_process = true;
        b.frame_unreadable = true;
    });
    let b = fake.browser();

    ok(&b, json!({ "action": "click", "x": 412, "y": 318 })).await;

    let sent = fake.params_of("input.performActions");
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert_eq!(sent[0]["context"], "frame-1");
    assert_eq!(sent[0]["actions"][0]["actions"][0]["x"], 404);
}

/// Over the page itself there is nothing to ask: one click, no probe.
#[tokio::test]
async fn a_click_on_the_page_itself_is_not_probed() {
    let fake = Fake::start().await;
    let b = fake.browser();

    ok(&b, json!({ "action": "click", "x": 412, "y": 318 })).await;

    assert_eq!(fake.count_of("input.performActions"), 1);
    assert_eq!(fake.last_params("input.performActions")["context"], "tab-1");
    assert!(probe_calls(&fake).is_empty());
}

/// Files go to a file input in the browsing context that owns it: a ref
/// listed "(in frame)" is an element of a same-origin frame's document, and
/// Firefox resolves an element only there — handed over in the tab, it
/// answered "no such element" for an input that was plainly there.
#[tokio::test]
async fn files_are_handed_over_in_the_context_that_owns_the_input() {
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("id.jpg");
    std::fs::write(&photo, "not really a photo").unwrap();
    for (owner, expected) in [(Some("frame-2"), "frame-2"), (None, "tab-1")] {
        let fake = Fake::start().await;
        fake.tweak(|b| {
            b.ref_is_file = true;
            b.file_in_frame = owner.map(str::to_string);
        });
        let b = fake.browser();

        let set = ok(
            &b,
            json!({ "action": "form_input", "ref": "ref_0", "value": photo.to_str().unwrap() }),
        )
        .await;

        assert!(set.text.contains("id.jpg"), "{}", set.text);
        let files = fake.last_params("input.setFiles");
        assert_eq!(files["context"], expected, "{files}");
        assert_eq!(files["element"], json!({ "sharedId": "node-1" }));
        assert_eq!(
            files["files"],
            json!([std::fs::canonicalize(&photo).unwrap().to_str().unwrap()])
        );
    }
}

/// The page that started this: the whole viewport is one cross-origin
/// `<iframe>`, and the top document is exactly viewport height. Measured on the
/// top document, a wheel that scrolled the frame reads as "the page did not
/// move: already at the bottom" — true of the page, and false of the thing
/// under the pointer. The frame's own browsing context is where it is measured.
#[tokio::test]
async fn a_scroll_over_a_cross_origin_frame_is_measured_in_the_frame() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.scroll_max = 0;
        b.frame = Some(("frame-1".into(), "https://x.example".into()));
    });
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "scroll", "delta_y": 500 })).await;

    assert!(
        done.text
            .contains("the frame (https://x.example) is now at y=500"),
        "{}",
        done.text
    );
    assert!(!done.text.contains("the page"), "{}", done.text);
    // Measured where the frame lives, at the point translated into it.
    let measured: Vec<Value> = fake
        .params_of("script.evaluate")
        .into_iter()
        .filter(|p| {
            p["expression"]
                .as_str()
                .is_some_and(|e| e.contains("scrollerAt("))
        })
        .collect();
    assert!(!measured.is_empty());
    for p in &measured {
        assert_eq!(p["target"]["context"], "frame-1", "{p}");
        let e = p["expression"].as_str().unwrap();
        assert!(e.contains("scrollerAt(632, 392)"), "{e}");
    }
    // One real wheel, sent into the frame at the translated point: a wheel
    // sent to the tab never reaches an out-of-process frame.
    assert_eq!(fake.count_of("input.performActions"), 1);
    let wheel = fake.last_params("input.performActions");
    assert_eq!(wheel["context"], "frame-1");
    assert_eq!(wheel["actions"][0]["actions"][0]["x"], 632);
    assert_eq!(wheel["actions"][0]["actions"][0]["y"], 392);
    // Not scrolled behind the wheel's back: the wheel did it.
    assert!(!done.text.contains("directly"), "{}", done.text);
}

#[tokio::test]
async fn a_cross_origin_frame_the_wheel_missed_is_scrolled_directly_in_its_context() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.scroll_max = 0;
        b.wheel_is_eaten = true;
        b.frame = Some(("frame-1".into(), "https://x.example".into()));
    });
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "scroll", "delta_y": 500 })).await;

    assert!(
        done.text.contains(
            "the wheel did not move the frame (https://x.example), so it was scrolled directly; now at y=500"
        ),
        "{}",
        done.text
    );
    let direct = fake
        .params_of("script.evaluate")
        .into_iter()
        .find(|p| {
            p["expression"]
                .as_str()
                .is_some_and(|e| e.contains("scrollBy("))
        })
        .expect("no direct scroll");
    assert_eq!(direct["target"]["context"], "frame-1");
}

/// A browser that will not take input aimed at a child context still gets the
/// wheel — at the tab, where it always went — and the frame is still what is
/// measured, and scrolled directly when the wheel missed it.
#[tokio::test]
async fn a_frame_that_refuses_input_gets_the_wheel_at_the_tab_instead() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.scroll_max = 0;
        b.frame = Some(("frame-1".into(), "https://x.example".into()));
        b.frame_refuses_input = true;
    });
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "scroll", "delta_y": 500 })).await;
    let wheels = fake.params_of("input.performActions");
    assert_eq!(wheels.len(), 2, "{wheels:?}");
    assert_eq!(wheels[0]["context"], "frame-1");
    assert_eq!(wheels[1]["context"], "tab-1");
    assert_eq!(wheels[1]["actions"][0]["actions"][0]["x"], 640);
    assert!(
        done.text.contains(
            "the wheel did not move the frame (https://x.example), so it was scrolled directly; now at y=500"
        ),
        "{}",
        done.text
    );
}

/// The edge that is reported is the frame's, not the page's.
#[tokio::test]
async fn a_cross_origin_frame_at_its_bottom_reports_its_own_edge() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.scroll_max = 0;
        b.frame = Some(("frame-1".into(), "https://x.example".into()));
        b.frame_top = 3000;
        b.frame_max = 3000;
    });
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "scroll", "delta_y": 500 })).await;
    assert!(
        done.text
            .contains("the frame (https://x.example) did not move: already at the bottom"),
        "{}",
        done.text
    );
}

/// When the frame cannot be measured, saying nothing true is better than
/// saying something about a different document.
#[tokio::test]
async fn an_unmeasurable_cross_origin_frame_is_admitted_not_mistaken_for_the_page() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.scroll_max = 0;
        b.frame = Some(("frame-1".into(), "https://x.example".into()));
        b.frame_unreadable = true;
    });
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "scroll", "delta_y": 500 })).await;
    assert!(
        done.text.contains(
            "the point is over a cross-origin frame (https://x.example) whose scroll position could not be read"
        ),
        "{}",
        done.text
    );
    assert!(!done.text.contains("did not move"), "{}", done.text);
    // The wheel was still sent: only the measurement failed.
    assert_eq!(fake.count_of("input.performActions"), 1);
}

/// A plain page is measured in the tab, exactly as before.
#[tokio::test]
async fn a_scroll_without_frames_is_measured_in_the_tab() {
    let fake = Fake::start().await;
    let b = fake.browser();
    let done = ok(&b, json!({ "action": "scroll", "delta_y": 500 })).await;
    assert!(
        done.text.contains("the page is now at y=500"),
        "{}",
        done.text
    );
    for p in fake.params_of("script.evaluate") {
        assert_eq!(p["target"]["context"], "tab-1", "{p}");
    }
}

/// `text` reads a cross-origin frame in its own context, and says where the
/// words came from.
#[tokio::test]
async fn text_includes_cross_origin_frames_labelled() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.frame = Some(("frame-1".into(), "https://x.example".into())));
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "text" })).await;
    assert!(done.text.contains("the page, as text"), "{}", done.text);
    assert!(
        done.text
            .contains("[in frame https://x.example]\nwords from inside the frame"),
        "{}",
        done.text
    );
}

/// A frame that will not answer does not cost the page its text.
#[tokio::test]
async fn text_survives_a_frame_that_will_not_answer() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.frame = Some(("frame-1".into(), "https://x.example".into()));
        b.frame_unreadable = true;
    });
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "text" })).await;
    assert!(done.text.contains("the page, as text"), "{}", done.text);
    assert!(
        done.text
            .contains("[in frame https://x.example: could not be read]"),
        "{}",
        done.text
    );
}

#[tokio::test]
async fn history_and_reload_go_where_they_say() {
    let fake = Fake::start().await;
    let b = fake.browser();

    ok(&b, json!({ "action": "back" })).await;
    assert_eq!(
        fake.last_params("browsingContext.traverseHistory")["delta"],
        -1
    );
    ok(&b, json!({ "action": "forward" })).await;
    assert_eq!(
        fake.last_params("browsingContext.traverseHistory")["delta"],
        1
    );
    ok(&b, json!({ "action": "reload" })).await;
    assert_eq!(
        fake.last_params("browsingContext.reload")["wait"],
        "interactive"
    );
}

#[tokio::test]
async fn history_and_reload_observe_loading_hydration_and_final_content() {
    use std::time::Duration;
    let fake = Fake::start().await;
    let b = fake.browser().with_load_wait(Duration::from_secs(2));
    ok(&b, json!({ "action": "screenshot" })).await;
    for action in ["back", "forward", "reload"] {
        let final_line = format!("button \"Hydrated {action}\" [ref_0]");
        let sample = |state: &str, busy: bool, quiet: u64, elements: Vec<String>| {
            json!({
                "url": "https://history.example/", "ready_state": state,
                "content": true, "busy": busy, "redirect": false, "matched": true,
                "quiet_ms": quiet, "age_ms": 10000, "elements": elements,
            })
        };
        fake.tweak(|b| {
            b.page_elements = vec!["button \"Before history\" [ref_0]".into()];
            b.readiness_samples = [
                sample(
                    "loading",
                    false,
                    0,
                    vec!["button \"Loading shell\" [ref_0]".into()],
                ),
                sample(
                    "interactive",
                    true,
                    0,
                    vec!["button \"Hydrating shell\" [ref_0]".into()],
                ),
                sample("interactive", false, 10000, vec![final_line.clone()]),
            ]
            .into();
        });
        let done = ok(&b, json!({ "action": action, "screenshot": false })).await;
        assert!(
            done.text.contains("readiness: ready; timed_out: false"),
            "{action}: {}",
            done.text
        );
        assert!(done.text.contains(&final_line), "{action}: {}", done.text);
        assert!(
            !done.text.contains("Loading shell") && !done.text.contains("Hydrating shell"),
            "{action}: {}",
            done.text
        );
        assert!(
            fake.behaviour.lock().unwrap().readiness_samples.is_empty(),
            "{action} skipped readiness observations"
        );
    }
    assert!(
        !fake
            .params_of("script.evaluate")
            .iter()
            .any(|params| params["expression"]
                .as_str()
                .is_some_and(
                    |expression| !expression.contains("const __bruhReadiness = true")
                        && (expression == "document.readyState"
                            || expression.contains("__bruhDomWatch"))
                )),
        "navigation readiness performed unused legacy watcher setup or polling"
    );
}

#[tokio::test]
async fn history_and_reload_report_loading_timeouts_without_claiming_final_content() {
    use std::time::Duration;
    let fake = Fake::start().await;
    let b = fake.browser().with_load_wait(Duration::from_millis(100));
    ok(&b, json!({ "action": "screenshot" })).await;
    for action in ["back", "forward", "reload"] {
        fake.tweak(|b| {
            b.loading_for = usize::MAX;
            b.page_elements = vec![format!("button \"Pending {action}\" [ref_0]")];
        });
        // No explicit wait options: navigation classification itself must run
        // the configured bounded observation path for every history action.
        let done = ok(&b, json!({ "action": action, "screenshot": false })).await;
        assert!(
            done.text.contains("readiness: loading; timed_out: true"),
            "{action}: {}",
            done.text
        );
        assert!(
            done.text.contains(&format!("Pending {action}")),
            "{action}: {}",
            done.text
        );
        assert!(
            !done.text.contains("readiness: ready"),
            "{action}: {}",
            done.text
        );
    }
}

/// Reading a page must not cost a screenshot: it is the most common thing the
/// model does and the tokens add up.
#[tokio::test]
async fn reading_the_page_takes_no_picture_of_it() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let text = ok(&b, json!({ "action": "text" })).await;
    assert!(text.text.contains("the page, as text"), "{}", text.text);
    assert!(text.images.is_empty());

    let evaluated = ok(&b, json!({ "action": "eval", "script": "1 + 1" })).await;
    assert!(
        evaluated.text.contains("evaluated 1 + 1"),
        "{}",
        evaluated.text
    );
    assert!(evaluated.images.is_empty());

    assert_eq!(
        fake.count_of("browsingContext.captureScreenshot"),
        0,
        "a read-only action photographed the page"
    );
}

/// Code asked for a value. It gets the value — plain JSON, unshortened — not
/// the model's bounded line with `url:` and `title:` appended to it.
#[tokio::test]
async fn eval_hands_code_plain_json_and_the_model_a_bounded_line() {
    let fake = Fake::start().await;
    let rows: Vec<Value> = (0..300)
        .map(|n| {
            json!({ "type": "object", "value": [
                ["price", { "type": "number", "value": n }],
                ["carrier", { "type": "string", "value": "LH" }],
            ]})
        })
        .collect();
    fake.tweak(|b| {
        b.url = "https://flights.example/".into();
        b.title = "Flights".into();
        b.eval_results
            .insert("rows()".into(), json!({ "type": "array", "value": rows }));
    });
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "eval", "script": "rows()" })).await;
    assert!(
        done.text
            .starts_with(r#"result: [{"price":0,"carrier":"LH"},{"price":1,"carrier":"LH"},"#),
        "{}",
        done.text
    );
    assert!(done.text.contains("[truncated: "), "{}", done.text);
    assert!(
        done.text.contains("url: https://flights.example/"),
        "{}",
        done.text
    );
    let value = done.code_value(false).expect("a value");
    assert_eq!(value["type"], "array");
    assert_eq!(value["truncated"], false);
    assert_eq!(value["url"], "https://flights.example/");
    assert_eq!(value["title"], "Flights");
    let got = value["value"].as_array().expect("the rows themselves");
    assert_eq!(got.len(), 300);
    assert_eq!(got[299], json!({ "price": 299, "carrier": "LH" }));
    // Code gets the page's key order too.
    assert_eq!(got[299].to_string(), r#"{"price":299,"carrier":"LH"}"#);
    assert!(value.get("readiness").is_none(), "{value}");

    // Data nests deeper than the tool's own scripts do.
    let params = fake
        .params_of("script.evaluate")
        .into_iter()
        .find(|params| params["expression"] == "rows()")
        .expect("the caller's script was evaluated");
    assert_eq!(params["serializationOptions"]["maxObjectDepth"], 32);
    assert_eq!(params["awaitPromise"], true);

    // A readiness observation that ran is part of the answer.
    let waited = ok(
        &b,
        json!({ "action": "eval", "script": "rows()", "wait_for": { "text": "LH" } }),
    )
    .await;
    let value = waited.code_value(false).unwrap();
    assert_eq!(value["readiness"]["state"], "ready", "{value}");
    assert_eq!(value["readiness"]["timed_out"], false, "{value}");
    assert_eq!(value["readiness"]["matched"], true, "{value}");
    assert!(value["readiness"]["elapsed_ms"].is_u64(), "{value}");
    assert!(
        waited.text.contains("readiness: ready; timed_out: false"),
        "{}",
        waited.text
    );
}

/// Every action hands code fields, not the lines written for the model
/// (`docs/specs/browser.md#what-code-receives`).
#[tokio::test]
async fn every_action_hands_code_fields_rather_than_lines() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.url = "https://shop.example/".into();
        b.title = "Shop".into();
        b.page_text = "2.459\u{a0}€ total".into();
    });
    let b = fake.browser();

    // An action: what happened, where the tab is, its elements afterwards,
    // and the picture when one was taken.
    let clicked = ok(&b, json!({ "action": "click", "x": 412, "y": 318 })).await;
    let value = clicked.code_value(false).unwrap();
    assert!(
        value["result"].as_str().unwrap().starts_with("clicked"),
        "{value}"
    );
    assert_eq!(value["url"], "https://shop.example/");
    assert_eq!(value["title"], "Shop");
    assert_eq!(
        value["elements"],
        json!(["button \"Save\" [ref_0]", "textbox \"Search\" [ref_1]"])
    );
    assert!(value["screenshot"]["path"].is_string(), "{value}");
    assert_eq!(value["screenshot"]["width"], 1);
    // The model is not sent an unchanged list again; code gets it every time.
    let again = ok(
        &b,
        json!({ "action": "click", "x": 412, "y": 318, "screenshot": false }),
    )
    .await;
    assert!(!again.text.contains("elements:"), "{}", again.text);
    let value = again.code_value(false).unwrap();
    assert_eq!(value["elements"].as_array().map(Vec::len), Some(2));
    assert!(value.get("screenshot").is_none(), "{value}");

    // Reads: the text whole and plain, the listing with its cursor.
    let text = ok(&b, json!({ "action": "text" })).await;
    let value = text.code_value(false).unwrap();
    assert_eq!(value["text"], "2.459 € total");
    assert_eq!(value["truncated"], false);
    assert_eq!(value["url"], "https://shop.example/");
    assert!(value.get("result").is_none(), "{value}");

    let page = ok(&b, json!({ "action": "read_page" })).await;
    let value = page.code_value(false).unwrap();
    assert_eq!(
        value["elements"],
        json!(["button \"Save\" [ref_0]", "textbox \"Search\" [ref_1]"])
    );
    assert_eq!(value["truncated"], false);
    assert_eq!(value["next_cursor"], Value::Null);

    let console = ok(&b, json!({ "action": "console" })).await;
    assert!(
        console.code_value(false).unwrap()["entries"].is_array(),
        "{}",
        console.text
    );

    let tabs = ok(&b, json!({ "action": "tabs" })).await;
    let value = tabs.code_value(false).unwrap();
    assert_eq!(value["tabs"][0]["index"], 0, "{value}");
    assert_eq!(value["tabs"][0]["url"], "https://shop.example/", "{value}");
    assert!(value.get("url").is_none(), "{value}");

    let closed = ok(&b, json!({ "action": "close" })).await;
    assert_eq!(closed.code_value(false).unwrap(), json!({ "closed": true }));
    let again = ok(&b, json!({ "action": "close" })).await;
    assert_eq!(again.code_value(false).unwrap(), json!({ "closed": false }));
}

/// A page that streams results never goes quiet. A caller that named what it
/// waits for gets it once it has held, rather than the whole timeout.
#[tokio::test]
async fn a_condition_that_holds_on_a_streaming_page_is_ready_without_dom_quiet() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    let sample = |matched: bool, matched_ms: u64| {
        json!({
            "url": "https://stream.example/", "ready_state": "interactive",
            "content": true, "busy": false, "redirect": false, "matched": matched,
            "quiet_ms": 0, "age_ms": 30000, "matched_ms": matched_ms,
        })
    };
    fake.tweak(|b| {
        b.readiness_samples = vec![
            sample(false, 0),
            sample(true, 0),
            sample(true, 800),
            sample(true, 1600),
            sample(true, 2400),
        ]
        .into();
    });
    let done = ok(
        &b,
        json!({ "action": "text", "wait_for": { "text": "Result" }, "timeout_ms": 30000 }),
    )
    .await;
    assert!(
        done.text.contains("readiness: ready; timed_out: false"),
        "{}",
        done.text
    );
    assert!(
        done.text.contains(
            "dom: still changing (wait_for matched for 1600 ms; more content may still arrive)"
        ),
        "{}",
        done.text
    );
    assert_eq!(fake.behaviour.lock().unwrap().readiness_samples.len(), 1);

    // Busy still vetoes a held condition.
    fake.tweak(|b| {
        let mut busy = sample(true, 5000);
        busy["busy"] = json!(true);
        b.readiness_samples = vec![busy; 100].into();
    });
    let done = ok(
        &b,
        json!({ "action": "text", "wait_for": { "text": "Result" }, "timeout_ms": 300 }),
    )
    .await;
    assert!(
        done.text.contains("readiness: loading; timed_out: true"),
        "{}",
        done.text
    );

    // Automatic readiness has no condition to trust, and keeps waiting for quiet.
    fake.tweak(|b| b.readiness_samples = vec![sample(true, 5000); 100].into());
    let done = ok(&b, json!({ "action": "text", "timeout_ms": 300 })).await;
    assert!(
        done.text.contains("readiness: loading; timed_out: true"),
        "{}",
        done.text
    );
    assert!(!done.text.contains("still changing"), "{}", done.text);
}

#[tokio::test]
async fn page_text_reports_no_break_spaces_as_spaces() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.page_text = "ab 2.459\u{a0}€ pro Person, 1\u{202f}234 km".into());
    let b = fake.browser();
    let done = ok(&b, json!({ "action": "text" })).await;
    assert!(
        done.text
            .contains("page text:\nab 2.459 € pro Person, 1 234 km"),
        "{}",
        done.text
    );
    assert!(!done.text.contains(['\u{a0}', '\u{202f}']), "{}", done.text);
}

#[tokio::test]
async fn the_screenshot_flag_overrides_the_default_both_ways() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let quiet = ok(
        &b,
        json!({ "action": "click", "x": 1, "y": 1, "screenshot": false }),
    )
    .await;
    assert!(
        quiet.images.is_empty(),
        "a declined screenshot was taken anyway"
    );
    assert!(!quiet.text.contains("screenshot:"), "{}", quiet.text);

    let loud = ok(&b, json!({ "action": "text", "screenshot": true })).await;
    assert_eq!(loud.images.len(), 1, "a requested screenshot was not taken");
}

/// One image per action is the dominant cost of a browsing session, and an
/// action that changed nothing produces the same pixels. Saying so in words is
/// cheaper than sending them again — and more informative.
#[tokio::test]
async fn an_identical_screenshot_is_described_rather_than_sent_twice() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.vary_shots = false);
    let b = fake.browser();

    let first = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert_eq!(first.images.len(), 1, "the first one has to be sent");

    let second = ok(&b, json!({ "action": "click", "x": 2, "y": 2 })).await;
    assert!(second.images.is_empty(), "sent the same pixels twice");
    assert!(second.text.contains("unchanged"), "{}", second.text);
    // And it names the file, so the earlier picture is still findable.
    assert!(second.text.contains(".png"), "{}", second.text);

    // A page that changes is photographed again.
    fake.tweak(|b| b.vary_shots = true);
    let third = ok(&b, json!({ "action": "click", "x": 3, "y": 3 })).await;
    assert_eq!(third.images.len(), 1, "a changed page was not photographed");
}

/// A model that *asked* for a screenshot is owed one: the earlier copy may be
/// long out of its context by the time it asks.
#[tokio::test]
async fn a_requested_screenshot_is_always_sent_even_when_identical() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.vary_shots = false);
    let b = fake.browser();

    ok(&b, json!({ "action": "screenshot" })).await;

    let again = ok(&b, json!({ "action": "screenshot" })).await;
    assert_eq!(
        again.images.len(),
        1,
        "declined a screenshot that was asked for"
    );

    let forced = ok(
        &b,
        json!({ "action": "click", "x": 1, "y": 1, "screenshot": true }),
    )
    .await;
    assert_eq!(forced.images.len(), 1, "declined a forced screenshot");
}

/// A coordinate click is otherwise blind: the same "clicked (x, y)" whether it
/// hit the button, the banner covering it, or nothing.
#[tokio::test]
async fn a_pointer_action_reports_what_it_landed_on() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.element_at = Some("button \"Publish\"".into()));
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "click", "x": 412, "y": 318 })).await;
    assert!(
        done.text
            .contains("clicked (412, 318) — on button \"Publish\""),
        "{}",
        done.text
    );

    // Asked before the click, because that is when it is true.
    let order = fake.methods();
    let asked = order.iter().position(|m| m == "script.evaluate").unwrap();
    let clicked = order
        .iter()
        .position(|m| m == "input.performActions")
        .unwrap();
    assert!(asked < clicked, "asked after the click: {order:?}");

    // Empty page is the interesting case: a model told only "clicked" would
    // click the same spot again.
    fake.tweak(|b| b.element_at = Some(String::new()));
    let nothing = ok(&b, json!({ "action": "click", "x": 5, "y": 5 })).await;
    assert!(
        nothing.text.contains("nothing is at that point"),
        "{}",
        nothing.text
    );
}

/// A ref is resolved through the page and then clicked at the point it turned
/// out to be — never dispatched straight at the element, which would reach one a
/// user could not and call that success.
#[tokio::test]
async fn clicking_a_ref_clicks_where_that_element_actually_is() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "click", "ref": "ref_12" })).await;

    // A real pointer sequence, at the resolved point.
    let source = &fake.last_params("input.performActions")["actions"][0];
    assert_eq!(source["type"], "pointer");
    assert_eq!(
        source["actions"][0],
        json!({ "type": "pointerMove", "x": 100, "y": 200, "duration": 100 })
    );
    assert!(
        done.text
            .contains("clicked ref_12 — button \"Save\" at (100, 200)"),
        "{}",
        done.text
    );
}

/// The overlay case, and the reason refs are safer than a bare `el.click()`:
/// the element is there, something is on top of it, and clicking would hit the
/// wrong thing. Refused, with the diagnosis — and nothing is clicked.
#[tokio::test]
async fn a_covered_ref_is_refused_and_nothing_is_clicked() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.ref_at.3 = Some("div#veil \"cookie notice\"".into()));
    let b = fake.browser();

    let failed = err(&b, json!({ "action": "click", "ref": "ref_0" })).await;

    assert!(failed.text.contains("under div#veil"), "{}", failed.text);
    assert!(failed.text.contains("button \"Save\""), "{}", failed.text);
    assert_eq!(
        fake.count_of("input.performActions"),
        0,
        "clicked the thing in the way"
    );
}

#[tokio::test]
async fn a_stale_ref_says_how_to_get_fresh_ones() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.ref_gone = Some("the element is no longer in the page".into()));
    let b = fake.browser();

    let failed = err(&b, json!({ "action": "click", "ref": "ref_4" })).await;

    assert!(
        failed.text.contains("no longer in the page"),
        "{}",
        failed.text
    );
    assert!(failed.text.contains("read_page"), "{}", failed.text);
    assert_eq!(fake.count_of("input.performActions"), 0);
}

#[tokio::test]
async fn reading_the_page_lists_what_can_be_acted_on_and_takes_no_picture() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "read_page" })).await;
    assert!(
        done.text.contains("[truncated: false; next_cursor: null]"),
        "{}",
        done.text
    );

    assert!(
        done.text.contains("button \"Save\" [ref_0]"),
        "{}",
        done.text
    );
    assert!(
        done.text.contains("textbox \"Search\" [ref_1]"),
        "{}",
        done.text
    );
    // A read is the alternative to looking, not an addition to it.
    assert!(done.images.is_empty(), "a page read photographed the page");
}

/// What makes refs faster than the coordinates they replace: the next call
/// already has them. And what keeps that affordable: only when they changed.
#[tokio::test]
async fn fresh_elements_ride_along_when_they_change_and_stay_quiet_when_they_do_not() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let first = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(first.text.contains("elements:"), "{}", first.text);
    assert!(first.text.contains("[ref_0]"), "{}", first.text);

    // Same page, same list: silence, which the description defines as "as you
    // were".
    let again = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(!again.text.contains("elements:"), "{}", again.text);

    // The page changes, and the list comes back.
    fake.tweak(|b| b.page_elements = vec!["button \"Publish\" [ref_2]".into()]);
    let changed = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(
        changed.text.contains("button \"Publish\" [ref_2]"),
        "{}",
        changed.text
    );
}

/// A read is a list the model has now seen, so the next action must not repeat
/// it straight back.
#[tokio::test]
async fn a_page_read_is_not_echoed_by_the_action_after_it() {
    let fake = Fake::start().await;
    let b = fake.browser();

    for _ in 0..2 {
        let read = ok(&b, json!({ "action": "read_page" })).await;
        assert!(
            read.text.contains("[truncated: false; next_cursor: null]"),
            "{}",
            read.text
        );
        let next = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
        assert!(!next.text.contains("elements:"), "{}", next.text);
    }
}

#[tokio::test]
async fn contenteditable_form_input_focuses_without_clicking_and_verifies_keyboard_input() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.form_replace = true);
    let b = fake.browser();

    let done = ok(
        &b,
        json!({ "action": "form_input", "ref": "ref_1", "value": "Martin" }),
    )
    .await;

    assert!(done.text.contains("ref_1 is now Martin"), "{}", done.text);
    let sources = &fake.last_params("input.performActions")["actions"];
    assert_eq!(sources.as_array().unwrap().len(), 1);
    assert_eq!(sources[0]["type"], "key");
    let expected: Vec<Value> = "Martin"
        .chars()
        .flat_map(|c| {
            [
                json!({ "type": "keyDown", "value": c.to_string() }),
                json!({ "type": "pause", "duration": 20 }),
                json!({ "type": "keyUp", "value": c.to_string() }),
                json!({ "type": "pause", "duration": 30 }),
            ]
        })
        .collect();
    assert_eq!(sources[0]["actions"], json!(expected));
    assert_eq!(fake.count_of("input.performActions"), 1);

    let calls = fake.seen.lock().unwrap();
    let input_at = calls
        .iter()
        .position(|call| call["method"] == "input.performActions")
        .unwrap();
    let readbacks: Vec<_> = calls
        .iter()
        .enumerate()
        .filter(|(_, call)| {
            call["method"] == "script.evaluate"
                && call["params"]["expression"]
                    .as_str()
                    .is_some_and(|script| script.contains("edited element was replaced"))
        })
        .collect();
    assert_eq!(readbacks.len(), 1, "text was read back more than once");
    assert!(readbacks[0].0 > input_at, "text was read before typing");
    for call in &calls[input_at + 1..] {
        if call["method"] == "script.evaluate" {
            let script = call["params"]["expression"].as_str().unwrap();
            assert!(
                !script.contains("dispatchEvent"),
                "post-input evaluation synthesized an event: {script}"
            );
        }
    }
}

/// Drive the caller's timeout, not just the pure duration calculator. Hold the
/// fake's reply while virtual time passes the normal 30s protocol budget, then
/// release it within the additional budget declared by this edit's pauses.
#[tokio::test]
async fn paced_text_edits_keep_the_reply_budget_beyond_the_default_timeout() {
    use std::time::Duration;

    for replace in [false, true] {
        let fake = Fake::start().await;
        let input_seen = Arc::new(tokio::sync::Notify::new());
        let reply_gate = Arc::new(tokio::sync::Notify::new());
        let text = "x".repeat(650);
        fake.tweak(|b| {
            b.form_replace = replace;
            b.replace_text = text.clone();
            b.input_seen = Some(input_seen.clone());
            b.input_reply_gate = Some(reply_gate.clone());
        });
        let b = fake.browser();
        let args = if replace {
            json!({ "action": "form_input", "ref": "ref_1", "value": text, "screenshot": false })
        } else {
            json!({ "action": "type", "ref": "ref_1", "text": text, "screenshot": false })
        };
        let action = run(&b, args);
        tokio::pin!(action);
        tokio::select! {
            _ = input_seen.notified() => {},
            done = &mut action => panic!("edit returned before input was held: {}", done.text),
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("edit never sent input"),
        }

        // Pause only once process startup and protocol I/O have reached the
        // barrier; neither depends on Tokio's virtual clock during this check.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::select! {
            biased;
            done = &mut action => panic!("paced edit used the default timeout (replace={replace}): {}", done.text),
            _ = std::future::ready(()) => {},
        }
        tokio::time::resume();

        reply_gate.notify_one();
        let done = tokio::time::timeout(Duration::from_secs(2), &mut action)
            .await
            .expect("paced edit did not finish after its reply was released");
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(fake.behaviour.lock().unwrap().text_value, text);
        assert_eq!(fake.count_of("input.performActions"), 1);
        ok(&b, json!({ "action": "close" })).await;
    }
}

#[tokio::test]
async fn discarded_text_is_retried_once_and_never_reported_as_success() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.form_replace = true;
        b.drop_text_input = true;
    });
    let b = fake.browser();

    let failed = err(
        &b,
        json!({ "action": "form_input", "ref": "ref_1", "value": "Martin" }),
    )
    .await;

    assert!(failed.text.contains("did not stick"), "{}", failed.text);
    assert!(failed.text.contains("field reads \"\""), "{}", failed.text);
    assert!(!failed.text.contains("is now Martin"), "{}", failed.text);
    assert_eq!(fake.count_of("input.performActions"), 2);
}

/// A newline in a value is a line break, so it is typed as Shift+Enter. Plain
/// Enter is a submit in every chat composer on the web, which would send the
/// value a paragraph at a time and leave the last paragraph in the box.
#[tokio::test]
async fn a_newline_in_a_value_is_typed_as_shift_enter() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.form_replace = true;
        b.replace_text = "one\ntwo".into();
    });
    let b = fake.browser();

    let done = ok(
        &b,
        json!({ "action": "form_input", "ref": "ref_1", "value": "one\ntwo" }),
    )
    .await;

    assert!(done.text.contains("ref_1 is now one\ntwo"), "{}", done.text);
    let actions = fake.last_params("input.performActions")["actions"][0]["actions"].clone();
    let pressed: Vec<&str> = actions
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["type"] == "keyDown")
        .filter_map(|a| a["value"].as_str())
        .collect();
    // Shift is held across the Enter, and let go again.
    assert_eq!(
        pressed,
        ["o", "n", "e", "\u{E008}", "\u{E007}", "t", "w", "o"]
    );
    let ups: Vec<&str> = actions
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["type"] == "keyUp")
        .filter_map(|a| a["value"].as_str())
        .collect();
    assert_eq!(ups, ["o", "n", "e", "\u{E007}", "\u{E008}", "t", "w", "o"]);
}

/// A page which acted on the newline would act on it again. One send is
/// recoverable; two are two messages in someone's chat.
#[tokio::test]
async fn a_dropped_multiline_edit_is_reported_rather_than_retried() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.form_replace = true;
        b.replace_text = "one\ntwo".into();
        b.drop_text_input = true;
    });
    let b = fake.browser();

    let failed = err(
        &b,
        json!({ "action": "form_input", "ref": "ref_1", "value": "one\ntwo" }),
    )
    .await;

    assert!(failed.text.contains("did not stick"), "{}", failed.text);
    assert!(failed.text.contains("not retried"), "{}", failed.text);
    assert_eq!(
        fake.count_of("input.performActions"),
        1,
        "the newline was pressed twice"
    );
}

/// Firefox drops the newline and submits the form around a single-line input,
/// so this is refused before a key is sent: there is no half-typed value to
/// describe and no submission to undo.
#[tokio::test]
async fn a_newline_is_refused_for_a_single_line_field_before_anything_is_typed() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.form_replace = true;
        b.replace_text = "one\ntwo".into();
        b.single_line_field = true;
    });
    let b = fake.browser();

    let refused = err(
        &b,
        json!({ "action": "form_input", "ref": "ref_1", "value": "one\ntwo" }),
    )
    .await;

    assert!(refused.text.contains("single-line"), "{}", refused.text);
    assert!(refused.text.contains("`key` Enter"), "{}", refused.text);
    assert_eq!(
        fake.count_of("input.performActions"),
        0,
        "keys were sent into a field which cannot hold them"
    );
}

/// `type` is the keystroke path, so its newline is Enter — and the field the
/// page submitted is empty on purpose. Reporting that as a failed edit sends a
/// model round the loop again, pressing Enter a second time.
#[tokio::test]
async fn a_type_ending_in_enter_reports_the_submit_instead_of_failing() {
    let fake = Fake::start().await;
    // Nothing lands in the control: the page took the Enter and cleared it.
    fake.tweak(|b| b.drop_text_input = true);
    let b = fake.browser();

    let done = ok(
        &b,
        json!({ "action": "type", "ref": "ref_1", "text": "query\n" }),
    )
    .await;

    assert!(
        done.text.contains("the last of them Enter"),
        "{}",
        done.text
    );
    assert!(done.text.contains("field now reads \"\""), "{}", done.text);
    assert_eq!(
        fake.count_of("input.performActions"),
        1,
        "Enter was pressed twice"
    );
}

#[tokio::test]
async fn form_input_reports_what_it_set_and_a_dead_ref_is_an_error() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let done = ok(
        &b,
        json!({ "action": "form_input", "ref": "ref_1", "value": "marmalade" }),
    )
    .await;
    assert!(done.text.contains("ref_1 is now filled"), "{}", done.text);

    fake.tweak(|b| b.ref_gone = Some("no page has been read yet".into()));
    let failed = err(
        &b,
        json!({ "action": "form_input", "ref": "ref_1", "value": "x" }),
    )
    .await;
    assert!(failed.text.contains("read_page"), "{}", failed.text);
}

/// One field per call is one model round trip per field, and a login is three.
/// This is the loss against Playwright MCP, closed.
#[tokio::test]
async fn a_whole_form_is_filled_in_one_call() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let done = ok(
        &b,
        json!({ "action": "form_fill", "fields": [
            { "ref": "ref_0", "value": "ada" },
            { "ref": "ref_1", "value": "hunter2" },
            { "ref": "ref_2", "value": true },
        ]}),
    )
    .await;

    assert!(done.text.contains("set ref_0 to filled"), "{}", done.text);
    assert!(done.text.contains("ref_2 to filled"), "{}", done.text);
    // One tool call is still one model round trip. Text fields may take their
    // own browser commands so they receive real keyboard events.
}

/// Stopping at the first field it cannot set is only useful if the model is
/// told what happened before it.
#[tokio::test]
async fn a_fill_that_stops_halfway_says_what_it_managed() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.fill_fails_at = Some(1));
    let b = fake.browser();

    let failed = err(
        &b,
        json!({ "action": "form_fill", "fields": [
            { "ref": "ref_0", "value": "ada" },
            { "ref": "ref_9", "value": "hunter2" },
            { "ref": "ref_2", "value": true },
        ]}),
    )
    .await;

    assert!(failed.text.contains("ref_9"), "{}", failed.text);
    assert!(
        failed.text.contains("set ref_0 to filled before that"),
        "{}",
        failed.text
    );
}

/// A ref click scrolls into view, so an element below the fold is as usable as
/// one on screen — and listing only what is visible costs a scroll and a second
/// read. This is the other loss, closed.
#[tokio::test]
async fn a_read_covers_the_whole_page_by_default() {
    let fake = Fake::start().await;
    let b = fake.browser();

    /// Did any read in this run cover the whole page, or narrow to the view?
    fn reads(fake: &Fake, all: bool) -> usize {
        let wanted = format!("const all = continuation ? continuation.all : {all}");
        fake.params_of("script.evaluate")
            .iter()
            .filter(|p| {
                p["expression"]
                    .as_str()
                    .is_some_and(|e| e.contains("__bruhRefs") && e.contains(wanted.as_str()))
            })
            .count()
    }

    ok(&b, json!({ "action": "read_page" })).await;
    assert!(reads(&fake, true) > 0, "read_page narrowed to the viewport");
    assert_eq!(
        reads(&fake, false),
        0,
        "something asked for the viewport only"
    );

    ok(&b, json!({ "action": "read_page", "filter": "viewport" })).await;
    assert_eq!(reads(&fake, false), 1, "the viewport filter was ignored");
}

/// A long page is not an excuse to spend the context window.
#[tokio::test]
async fn a_long_page_is_truncated_and_says_so() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.page_text = "x".repeat(50_000));
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "text" })).await;

    assert!(done.text.contains("truncated"), "not truncated");
    assert!(done.text.len() < 20_000, "still {} bytes", done.text.len());
}

/// One browser, however many calls. If this regresses, every call pays a
/// Firefox startup and the page is new every time.
#[tokio::test]
async fn one_browser_serves_every_call() {
    let fake = Fake::start().await;
    let b = fake.browser();

    ok(&b, json!({ "action": "navigate", "url": "example.com" })).await;
    ok(&b, json!({ "action": "click", "x": 1, "y": 2 })).await;
    ok(&b, json!({ "action": "type", "text": "abc" })).await;
    ok(&b, json!({ "action": "text" })).await;

    assert_eq!(fake.count_of("session.new"), 1, "the browser was restarted");
    assert_eq!(
        fake.connections.load(Ordering::SeqCst),
        1,
        "reconnected mid-session"
    );
}

/// Two calls arriving together must not race into two browsers. The agent
/// serializes this tool, but the lock is what makes that true rather than
/// incidental.
#[tokio::test]
async fn calls_that_arrive_together_start_one_browser() {
    let fake = Fake::start().await;
    let b = Arc::new(fake.browser());

    let mut running = Vec::new();
    for i in 0..4 {
        let b = b.clone();
        running.push(tokio::spawn(async move {
            run(&b, json!({ "action": "click", "x": i, "y": i })).await
        }));
    }
    for job in running {
        let done = job.await.unwrap();
        assert!(!done.is_error, "{}", done.text);
    }

    assert_eq!(
        fake.count_of("session.new"),
        1,
        "started more than one browser"
    );
    assert_eq!(fake.count_of("input.performActions"), 4, "lost a call");
}

/// Escape drops the turn's future mid-call. RFC 0003's promise is that this
/// cancels the *command* and not the session, and that the caller who gave up
/// does not poison the next one.
#[tokio::test]
async fn a_cancelled_call_leaves_the_session_working() {
    let fake = Fake::start().await;
    let b = fake.browser();

    ok(&b, json!({ "action": "screenshot" })).await;

    // Abandoned before it can finish, the way a dropped turn abandons one.
    let cancelled = tokio::time::timeout(
        std::time::Duration::from_nanos(1),
        b.run(json!({ "action": "click", "x": 1, "y": 1 }), &ctx()),
    )
    .await;
    assert!(cancelled.is_err(), "the call was too fast to cancel");

    // The session is the same session, and answers correctly.
    let done = ok(&b, json!({ "action": "navigate", "url": "example.com" })).await;
    assert!(
        done.text.contains("url: https://example.com"),
        "{}",
        done.text
    );
    assert_eq!(
        fake.count_of("session.new"),
        1,
        "cancelling restarted the browser"
    );
    assert_eq!(fake.connections.load(Ordering::SeqCst), 1);
}

/// Many abandoned calls must not accumulate anywhere. The actor sweeps the
/// callers who stopped listening; this drives that path from the outside.
#[tokio::test]
async fn many_cancelled_calls_do_not_wedge_the_session() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    for i in 0..50 {
        let _ = tokio::time::timeout(
            std::time::Duration::from_nanos(1),
            b.run(json!({ "action": "click", "x": i, "y": i }), &ctx()),
        )
        .await;
    }

    ok(&b, json!({ "action": "text" })).await;
    assert_eq!(fake.count_of("session.new"), 1);
}

/// A click that opens a tab is invisible in the screenshot that follows. The
/// model has to be told, or it keeps driving the page underneath.
#[tokio::test]
async fn a_tab_opening_behind_the_models_back_is_reported() {
    let fake = Fake::start().await;
    let b = fake.browser();
    // Establish the session first: a tab that opens *during* startup is a tab
    // that was already there, which is the next test.
    ok(&b, json!({ "action": "screenshot" })).await;

    fake.tweak(|b| {
        b.events = vec![json!({
            "type": "event", "method": "browsingContext.contextCreated",
            "params": { "context": "tab-2", "url": "https://login.example/", "parent": null },
        })]
    });

    let done = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;

    assert!(
        done.text
            .contains("a new tab opened: https://login.example/"),
        "{}",
        done.text
    );
    assert!(done.text.contains("`tabs`"), "{}", done.text);

    // Reported once, not on every call afterwards.
    let next = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(!next.text.contains("a new tab"), "{}", next.text);
}

/// Subscribing to `contextCreated` replays the tabs that already exist, so a
/// fresh session hears about its own tab as if it had just opened. Announcing
/// that sends the model looking for a tab that has been there all along — which
/// is what it did until the benchmark caught it.
#[tokio::test]
async fn tabs_that_existed_before_the_session_are_not_announced() {
    let fake = Fake::start().await;
    // What Firefox does on subscribe: one event per open tab, including the one
    // about to be driven.
    fake.tweak(|b| {
        b.events = vec![
            json!({
                "type": "event", "method": "browsingContext.contextCreated",
                "params": { "context": "tab-1", "url": "about:blank", "parent": null },
            }),
            json!({
                "type": "event", "method": "browsingContext.contextCreated",
                "params": { "context": "tab-2", "url": "about:blank", "parent": null },
            }),
        ]
    });
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "navigate", "url": "example.com" })).await;

    assert!(
        !done.text.contains("a new tab"),
        "announced a tab that was already open: {}",
        done.text
    );
}

/// And the tab being driven is never a new tab, whatever order events arrive in.
#[tokio::test]
async fn the_current_tab_is_never_reported_as_newly_opened() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    fake.tweak(|b| {
        b.events = vec![json!({
            "type": "event", "method": "browsingContext.contextCreated",
            "params": { "context": "tab-1", "url": "https://example.com/", "parent": null },
        })]
    });

    let done = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(!done.text.contains("a new tab"), "{}", done.text);
}

#[tokio::test]
async fn the_tab_being_driven_closing_is_reported_as_such() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    fake.tweak(|b| {
        b.events = vec![json!({
            "type": "event", "method": "browsingContext.contextDestroyed",
            "params": { "context": "tab-1", "parent": null },
        })]
    });

    let done = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(
        done.text.contains("the tab being driven was closed"),
        "{}",
        done.text
    );
}

/// A vanished target must not cause input to be retried in another context.
#[tokio::test]
async fn a_tab_that_closes_under_the_action_fails_without_retrying() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    fake.tweak(|b| {
        b.error_once_on = Some("input.performActions".into());
        b.error_kind = "no such frame".into();
        b.contexts = vec!["tab-9".into()];
        b.events = vec![json!({
            "type": "event", "method": "browsingContext.contextDestroyed",
            "params": { "context": "tab-1", "parent": null },
        })];
    });

    let failed = err(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(failed.text.contains("no such frame"), "{}", failed.text);
    assert_eq!(fake.count_of("input.performActions"), 1);
}

/// A modal dialog blocks every command in the browser, and no click can reach
/// it. If this regresses, one `alert()` wedges the session for good.
#[tokio::test]
async fn a_dialog_is_answered_without_being_asked_and_is_reported() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.events = vec![json!({
            "type": "event", "method": "browsingContext.userPromptOpened",
            "params": { "context": "tab-1", "type": "confirm", "message": "delete everything?" },
        })]
    });
    let b = fake.browser();

    ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;

    // Answered by the actor, unprompted, with no caller waiting on it.
    let handled = fake.params_of("browsingContext.handleUserPrompt");
    assert_eq!(handled.len(), 1, "the dialog was never answered");
    assert_eq!(handled[0]["accept"], true);

    // And what it said survives, because that is the interesting part.
    let console = ok(&b, json!({ "action": "console" })).await;
    assert!(
        console
            .text
            .contains("[confirm] delete everything? (accepted)"),
        "{}",
        console.text
    );
}

#[tokio::test]
async fn tabs_lists_what_is_open_and_marks_the_current_one() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.extra_tabs = vec!["https://second.example/".into()]);
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "tabs" })).await;

    assert!(
        done.text.contains("0: about:blank (current)"),
        "{}",
        done.text
    );
    assert!(
        done.text.contains("1: https://second.example/"),
        "{}",
        done.text
    );
    // Listing is reading.
    assert!(done.images.is_empty());
}

#[tokio::test]
async fn switching_tabs_pins_the_viewport_of_the_one_switched_to() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.extra_tabs = vec!["https://second.example/".into()]);
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    let done = ok(&b, json!({ "action": "tab", "index": 1 })).await;
    assert!(done.text.contains("switched to tab 1"), "{}", done.text);
    // A tab that was never pinned has its own viewport, and every coordinate
    // read off the screenshot would be wrong.
    let pinned = fake.last_params("browsingContext.setViewport");
    assert_eq!(pinned["context"], "tab-2");
    assert_eq!(pinned["viewport"], Value::Null);
    assert_eq!(pinned["devicePixelRatio"], 1.0);
    assert_eq!(
        fake.last_params("browsingContext.activate")["context"],
        "tab-2"
    );

    // And the screenshot that comes back is of the tab switched *to*. Reading
    // the context back after the action is what makes this true; without it the
    // model gets a picture of the tab it just left.
    assert_eq!(
        fake.last_params("browsingContext.captureScreenshot")["context"],
        "tab-2"
    );
    assert_eq!(
        fake.last_params("script.evaluate")["target"]["context"],
        "tab-2",
        "the url line was read from the wrong tab"
    );
    assert_eq!(done.images.len(), 1);

    // Selecting a tab does not change the default on the next call.
    ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert_eq!(fake.last_params("input.performActions")["context"], "tab-1");
    ok(&b, json!({ "action": "click", "tab": 1, "x": 1, "y": 1 })).await;
    assert_eq!(fake.last_params("input.performActions")["context"], "tab-2");
}

#[tokio::test]
async fn losing_the_resolved_target_during_input_never_replays_into_a_surviving_tab() {
    use std::time::Duration;
    let fake = Fake::start().await;
    fake.tweak(|b| b.contexts = vec!["tab-a".into(), "tab-b".into()]);
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    fake.seen.lock().unwrap().clear();
    let input_seen = Arc::new(tokio::sync::Notify::new());
    let reply_gate = Arc::new(tokio::sync::Notify::new());
    fake.tweak(|b| {
        b.input_seen = Some(input_seen.clone());
        b.input_reply_gate = Some(reply_gate.clone());
        b.error_once_on = Some("input.performActions".into());
        b.error_kind = "no such frame".into();
    });
    let action = err(&b, json!({ "action": "click", "x": 3, "y": 4 }));
    tokio::pin!(action);
    tokio::select! {
        _ = input_seen.notified() => {},
        result = &mut action => panic!("returned before input was in flight: {}", result.text),
        _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("input never reached the resolved tab"),
    }
    assert_eq!(
        fake.last_params("browsingContext.setViewport")["context"],
        "tab-a"
    );
    assert_eq!(fake.last_params("input.performActions")["context"], "tab-a");
    // One resolution of the tab index. A tree rooted at the resolved tab (the
    // lookup for frames in closed shadow roots) never chooses a tab.
    let resolutions = fake
        .params_of("browsingContext.getTree")
        .into_iter()
        .filter(|p| p.get("root").is_none())
        .count();
    assert_eq!(resolutions, 1);
    // Only now, after admission and the native input request, does A vanish.
    // A retry that resolves the surviving index 0 would now target B.
    fake.tweak(|b| {
        b.contexts = vec!["tab-b".into()];
        b.events.push(
            json!({ "type": "event", "method": "browsingContext.contextDestroyed",
            "params": { "context": "tab-a", "parent": null } }),
        );
    });
    reply_gate.notify_one();
    let failed = tokio::time::timeout(Duration::from_secs(2), &mut action)
        .await
        .expect("failed input was not returned");
    assert!(failed.text.contains("no such frame"), "{}", failed.text);
    assert!(failed.images.is_empty());
    let inputs = fake.params_of("input.performActions");
    assert_eq!(inputs.len(), 1, "input was replayed: {inputs:?}");
    assert_eq!(inputs[0]["context"], "tab-a");
    assert_eq!(fake.count_of("browsingContext.captureScreenshot"), 0);
    for call in fake.seen.lock().unwrap().iter() {
        assert_ne!(
            call["params"]["target"]["context"], "tab-b",
            "output read the surviving tab: {call}"
        );
        assert_ne!(
            call["params"]["context"], "tab-b",
            "operation switched to the surviving tab: {call}"
        );
    }
    assert_eq!(fake.behaviour.lock().unwrap().contexts, ["tab-b"]);
}

/// Failed input must not produce a misleading screenshot from another tab.
#[tokio::test]
async fn a_vanished_target_does_not_return_another_tabs_screenshot() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    fake.tweak(|b| {
        b.error_once_on = Some("input.performActions".into());
        b.error_kind = "no such frame".into();
        b.contexts = vec!["tab-9".into()];
    });

    let failed = err(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(failed.text.contains("no such frame"), "{}", failed.text);
    assert!(failed.images.is_empty());
    assert_eq!(fake.count_of("browsingContext.captureScreenshot"), 1);
}

/// Every tab closing is a state the tool can be in, and "no tabs open" is a
/// more useful thing to say than an empty list.
#[tokio::test]
async fn listing_tabs_when_there_are_none_says_so() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    // Every tab gone, as a browser being torn down looks.
    fake.tweak(|b| b.contexts = vec!["gone".into()]);
    fake.tweak(|b| b.contexts.clear());
    fake.tweak(|b| b.empty_tree = true);

    let done = ok(&b, json!({ "action": "tabs" })).await;
    assert!(done.text.contains("no tabs open"), "{}", done.text);
}

#[tokio::test]
async fn global_tabs_polling_drains_open_and_closed_events_without_historical_announcements() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    for generation in 0..20 {
        let popup = format!("popup-{generation}");
        fake.tweak(|b| {
            b.contexts = vec!["tab-1".into(), popup.clone()];
            b.events.push(json!({ "type": "event", "method": "browsingContext.contextCreated",
                "params": { "context": popup, "url": format!("https://popup-{generation}.example/"), "parent": null } }));
        });
        let opened = ok(&b, json!({ "action": "tabs" })).await;
        assert!(opened.text.contains("1:"), "{}", opened.text);
        assert!(!opened.text.contains("new tab opened"), "{}", opened.text);
        fake.tweak(|b| {
            b.contexts = vec!["tab-1".into()];
            b.events.push(
                json!({ "type": "event", "method": "browsingContext.contextDestroyed",
                "params": { "context": popup, "parent": null } }),
            );
        });
        let closed = ok(&b, json!({ "action": "tabs" })).await;
        assert!(!closed.text.contains("1:"), "{}", closed.text);
    }
    // If global polls left the actor's event buffer undrained, this first
    // scoped call would replay all forty historical announcements.
    let next = ok(&b, json!({ "action": "eval", "script": "document.title" })).await;
    assert!(!next.text.contains("new tab opened"), "{}", next.text);
    assert!(!next.text.contains("a tab closed"), "{}", next.text);
    assert!(
        !next.text.contains("the tab being driven was closed"),
        "{}",
        next.text
    );
    let repeated = ok(&b, json!({ "action": "eval", "script": "document.title" })).await;
    assert!(
        !repeated.text.contains("new tab opened") && !repeated.text.contains("a tab closed"),
        "{}",
        repeated.text
    );
    assert_eq!(
        fake.count_of("browsingContext.captureScreenshot"),
        1,
        "global polls collected tab-scoped output"
    );
}

#[tokio::test]
async fn per_call_tab_targeting_applies_to_reads_navigation_and_output() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.extra_tabs = vec!["https://second.example/".into()];
        for (context, label) in [("tab-1", "one"), ("tab-2", "two")] {
            b.tab_elements.insert(
                context.into(),
                vec![format!("button \"read-tab-{label}\" [ref_0]")],
            );
            b.tab_evals
                .insert(context.into(), format!("eval-tab-{label}"));
        }
    });
    let b = fake.browser();
    ok(
        &b,
        json!({ "action": "navigate", "url": "https://target.example/", "tab": 1 }),
    )
    .await;
    assert_eq!(
        fake.last_params("browsingContext.navigate")["context"],
        "tab-2"
    );
    ok(&b, json!({ "action": "screenshot", "tab": 1 })).await;
    assert_eq!(
        fake.last_params("browsingContext.captureScreenshot")["context"],
        "tab-2"
    );

    // These checks select the requested evaluations, never the later location
    // evaluation, and assert data that differs between the two fake contexts.
    for (tab, label, other) in [(Some(1), "two", "one"), (None, "one", "two")] {
        let mut read = json!({ "action": "read_page" });
        let mut evaluate = json!({ "action": "eval", "script": "window.__tabTargetProbe" });
        if let Some(index) = tab {
            read["tab"] = json!(index);
            evaluate["tab"] = json!(index);
        }
        let listed = ok(&b, read).await;
        assert!(
            listed
                .text
                .contains(&format!("button \"read-tab-{label}\"")),
            "{}",
            listed.text
        );
        assert!(
            !listed.text.contains(&format!("read-tab-{other}")),
            "{}",
            listed.text
        );
        let evaluated = ok(&b, evaluate).await;
        assert_eq!(
            evaluated.text.lines().next(),
            Some(format!("result: eval-tab-{label}").as_str())
        );
    }
    let evaluations = fake.params_of("script.evaluate");
    let operation_contexts = |marker: &str| {
        evaluations
            .iter()
            .filter(|params| {
                params["expression"]
                    .as_str()
                    .is_some_and(|expression| expression.contains(marker))
            })
            .map(|params| params["target"]["context"].as_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        operation_contexts("const snapshot = true"),
        ["tab-2", "tab-1"]
    );
    assert_eq!(
        operation_contexts("window.__tabTargetProbe"),
        ["tab-2", "tab-1"]
    );

    let before = fake.count_of("input.performActions");
    let failed = err(&b, json!({ "action": "click", "tab": 9, "x": 1, "y": 1 })).await;
    assert!(failed.text.contains("no tab 9"), "{}", failed.text);
    assert_eq!(fake.count_of("input.performActions"), before);
    ok(&b, json!({ "action": "tabs", "tab": 99 })).await;
    ok(&b, json!({ "action": "close", "tab": 99 })).await;
}

#[tokio::test]
async fn legacy_tab_index_wins_over_conflicting_tab_without_changing_the_default() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.extra_tabs = vec!["https://second.example/".into()];
        for (context, label) in [("tab-1", "first"), ("tab-2", "second")] {
            b.tab_elements.insert(
                context.into(),
                vec![format!("button \"{label} legacy control\" [ref_0]")],
            );
            b.tab_evals
                .insert(context.into(), format!("{label} legacy probe"));
            b.tab_locations.insert(
                context.into(),
                (
                    format!("https://{label}-output.example/"),
                    format!("{label} output title"),
                ),
            );
        }
    });
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    fake.seen.lock().unwrap().clear();
    let switched = ok(&b, json!({ "action": "tab", "index": 1, "tab": 0 })).await;
    assert_eq!(
        fake.last_params("browsingContext.activate")["context"],
        "tab-2"
    );
    assert_eq!(
        fake.last_params("browsingContext.setViewport")["context"],
        "tab-2"
    );
    assert_eq!(
        fake.last_params("browsingContext.captureScreenshot")["context"],
        "tab-2"
    );
    let reads = fake.params_of("script.evaluate");
    assert!(reads.iter().any(|params| {
        params["expression"].as_str().is_some_and(|expression| {
            expression.contains("const snapshot = false") && expression.contains("__bruhRefs")
        })
    }));
    assert!(
        reads
            .iter()
            .all(|params| params["target"]["context"] == "tab-2"),
        "wrong-context reads: {reads:?}"
    );
    assert!(
        switched.text.contains("switched to tab 1"),
        "{}",
        switched.text
    );
    assert!(
        switched
            .text
            .contains("url: https://second-output.example/"),
        "{}",
        switched.text
    );
    assert!(
        switched.text.contains("title: second output title"),
        "{}",
        switched.text
    );
    assert!(
        switched.text.contains("button \"second legacy control\""),
        "{}",
        switched.text
    );
    assert!(
        !switched.text.contains("first legacy control"),
        "{}",
        switched.text
    );
    assert_eq!(switched.images.len(), 1);

    let default = ok(
        &b,
        json!({ "action": "eval", "script": "window.__tabTargetProbe" }),
    )
    .await;
    assert!(
        default.text.starts_with("result: first legacy probe\n"),
        "{}",
        default.text
    );
    assert!(
        default.text.contains("url: https://first-output.example/"),
        "{}",
        default.text
    );
    let actual_eval = fake
        .params_of("script.evaluate")
        .into_iter()
        .find(|params| params["expression"] == "window.__tabTargetProbe")
        .unwrap();
    assert_eq!(actual_eval["target"]["context"], "tab-1");
    assert_eq!(
        fake.last_params("browsingContext.setViewport")["context"],
        "tab-1"
    );
}

#[tokio::test]
async fn global_tabs_refuses_forced_screenshots_instead_of_silently_ignoring_them() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    let before = fake.methods();
    let failed = err(&b, json!({ "action": "tabs", "screenshot": true })).await;
    assert!(
        failed.text.contains("does not accept `screenshot: true`"),
        "{}",
        failed.text
    );
    assert_eq!(
        fake.methods(),
        before,
        "rejected combination sent browser commands"
    );
    let listed = ok(&b, json!({ "action": "tabs", "screenshot": false })).await;
    assert!(listed.text.contains("tabs:"), "{}", listed.text);
    assert!(listed.images.is_empty());
    assert_eq!(fake.count_of("browsingContext.captureScreenshot"), 1);
    let screenshot = ok(
        &b,
        json!({ "action": "screenshot", "tab": 0, "screenshot": true }),
    )
    .await;
    assert_eq!(screenshot.images.len(), 1);
}

#[tokio::test]
async fn identical_tab_content_does_not_share_output_deduplication() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.extra_tabs = vec!["https://second.example/".into()];
        b.vary_shots = false;
    });
    let b = fake.browser();
    for tab in [0, 1] {
        let first = ok(&b, json!({ "action": "click", "tab": tab, "x": 1, "y": 1 })).await;
        assert_eq!(first.images.len(), 1, "{}", first.text);
        assert!(first.text.contains("elements:"), "{}", first.text);
    }
    for tab in [0, 1] {
        let repeat = ok(&b, json!({ "action": "click", "tab": tab, "x": 1, "y": 1 })).await;
        assert!(repeat.images.is_empty(), "{}", repeat.text);
        assert!(!repeat.text.contains("elements:"), "{}", repeat.text);
    }
}

#[tokio::test]
async fn closed_tab_output_caches_are_evicted_even_by_global_tabs() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.extra_tabs = vec!["https://second.example/".into()];
        b.vary_shots = false;
    });
    let b = fake.browser();
    for global in [true, false] {
        let first = ok(&b, json!({ "action": "click", "tab": 1, "x": 1, "y": 1 })).await;
        assert_eq!(first.images.len(), 1, "{}", first.text);
        assert!(first.text.contains("elements:"), "{}", first.text);
        fake.tweak(|b| b.extra_tabs.clear());
        if global {
            ok(&b, json!({ "action": "tabs" })).await;
        } else {
            ok(&b, json!({ "action": "eval", "script": "document.title" })).await;
        }
        // Reuse the fake context id to observe eviction behavior. Real Firefox
        // gives replacement tabs new ids, leaving stale entries invisible.
        fake.tweak(|b| b.extra_tabs = vec!["https://replacement.example/".into()]);
    }
    let replacement = ok(&b, json!({ "action": "click", "tab": 1, "x": 1, "y": 1 })).await;
    assert_eq!(replacement.images.len(), 1, "{}", replacement.text);
    assert!(
        replacement.text.contains("elements:"),
        "{}",
        replacement.text
    );
}

#[tokio::test]
async fn concurrent_calls_keep_target_selection_action_and_output_together() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.extra_tabs = vec!["https://second.example/".into()]);
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    fake.seen.lock().unwrap().clear();
    tokio::join!(
        ok(&b, json!({ "action": "click", "tab": 0, "x": 1, "y": 1 })),
        ok(&b, json!({ "action": "click", "tab": 1, "x": 2, "y": 2 })),
    );
    let seen = fake.seen.lock().unwrap();
    let mut contexts = Vec::new();
    for call in seen.iter() {
        let params = &call["params"];
        if let Some(context) = params["context"]
            .as_str()
            .or_else(|| params["target"]["context"].as_str())
            && contexts.last().copied() != Some(context)
        {
            contexts.push(context);
        }
    }
    assert_eq!(contexts.len(), 2, "calls interleaved: {contexts:?}");
    assert_ne!(contexts[0], contexts[1]);
}

#[tokio::test]
async fn asking_for_a_tab_that_is_not_there_says_how_many_are() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let failed = err(&b, json!({ "action": "tab", "index": 7 })).await;

    assert!(failed.text.contains("no tab 7"), "{}", failed.text);
    assert!(failed.text.contains("1 open"), "{}", failed.text);
}

/// A resize at runtime re-pins the tab it is on, and every tab switched to
/// afterwards gets the new size too, not the one the session started with.
#[tokio::test]
async fn set_viewport_resizes_this_tab_and_every_tab_switched_to() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.extra_tabs = vec!["https://second.example/".into()]);
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    let done = ok(
        &b,
        json!({ "action": "set_viewport", "viewport": "1920x1080" }),
    )
    .await;
    assert!(
        done.text.contains("viewport set to 1920x1080"),
        "{}",
        done.text
    );
    let pinned = fake.last_params("browsingContext.setViewport");
    assert_eq!(pinned["context"], "tab-1");
    assert_eq!(pinned["viewport"], Value::Null);
    assert_eq!(pinned["devicePixelRatio"], 1.0);

    ok(&b, json!({ "action": "tab", "index": 1 })).await;
    let pinned = fake.last_params("browsingContext.setViewport");
    assert_eq!(pinned["context"], "tab-2");
    assert_eq!(pinned["viewport"], Value::Null);
    assert_eq!(pinned["devicePixelRatio"], 1.0);

    // And the default scroll point is the middle of the new size.
    ok(&b, json!({ "action": "scroll", "delta_y": 100 })).await;
    let wheel = fake.last_params("input.performActions");
    assert!(wheel.to_string().contains("\"x\":960"), "{wheel}");
    assert!(wheel.to_string().contains("\"y\":540"), "{wheel}");
}

#[tokio::test]
async fn set_viewport_resizes_window_with_chrome_and_adapts_to_wm_constraints() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.window_chrome = Some((16, 86));
        b.window_inner = (1000, 600);
    });
    let b = fake.browser();

    // Startup resizes the window to inner 1280x800 + chrome (16x86).
    ok(&b, json!({ "action": "screenshot" })).await;
    let state = fake.last_params("browser.setClientWindowState");
    assert_eq!(state["width"], 1296);
    assert_eq!(state["height"], 886);
    assert_eq!(state["state"], "normal");

    // Runtime set_viewport resizes the window with chrome.
    let resized = ok(
        &b,
        json!({ "action": "set_viewport", "viewport": "1600x900" }),
    )
    .await;
    assert!(
        resized.text.contains("viewport set to 1600x900"),
        "{}",
        resized.text
    );
    let state = fake.last_params("browser.setClientWindowState");
    assert_eq!(state["width"], 1616);
    assert_eq!(state["height"], 986);

    // If a tiling WM refuses to resize, the tool reports the actual size and
    // centers default scrolls inside it.
    fake.tweak(|b| {
        b.window_inner = (1000, 500);
        b.window_locked = true;
    });
    let constrained = ok(
        &b,
        json!({ "action": "set_viewport", "viewport": "1920x1080" }),
    )
    .await;
    assert!(
        constrained
            .text
            .contains("viewport set to 1000x500 (requested 1920x1080"),
        "{}",
        constrained.text
    );
    ok(&b, json!({ "action": "scroll", "delta_y": 100 })).await;
    let wheel = fake.last_params("input.performActions");
    assert!(wheel.to_string().contains("\"x\":500"), "{wheel}");
    assert!(wheel.to_string().contains("\"y\":250"), "{wheel}");
}

/// A vanished context fails closed, while a later call can resolve a new tab.
#[tokio::test]
async fn a_vanished_tab_fails_without_replaying_input() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    // The next input fails the way BiDi reports an unknown context, once.
    fake.tweak(|b| {
        b.error_once_on = Some("input.performActions".into());
        b.error_kind = "no such frame".into();
        b.contexts = vec!["tab-9".into()];
    });

    let failed = err(&b, json!({ "action": "click", "x": 3, "y": 4 })).await;
    assert!(failed.text.contains("no such frame"), "{}", failed.text);
    assert_eq!(fake.count_of("input.performActions"), 1);
    // A fresh call, not an implicit retry, may target the replacement.
    ok(&b, json!({ "action": "click", "x": 3, "y": 4 })).await;
    assert_eq!(fake.last_params("input.performActions")["context"], "tab-9");
    assert_eq!(fake.count_of("session.new"), 1, "the browser was restarted");
}

/// A browser that fails input must fail once, not replay it.
#[tokio::test]
async fn a_tab_that_never_comes_back_fails_once_and_stops() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    fake.tweak(|b| {
        b.error_on = Some("input.performActions".into());
        b.error_kind = "no such frame".into();
    });

    let failed = err(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;

    assert!(failed.text.contains("no such frame"), "{}", failed.text);
    assert_eq!(
        fake.count_of("input.performActions"),
        1,
        "replayed input after the target vanished"
    );
}

#[tokio::test]
async fn readiness_preserves_closed_tab_and_transport_failures() {
    for close_transport in [false, true] {
        let fake = Fake::start().await;
        fake.tweak(|b| b.extra_tabs = vec!["https://second.example/".into()]);
        let b = fake.browser();
        ok(&b, json!({ "action": "screenshot" })).await;
        fake.tweak(|b| {
            if close_transport {
                b.hang_up_on = Some("script.evaluate".into());
            } else {
                b.error_on = Some("script.evaluate".into());
                b.error_kind = "no such frame".into();
            }
        });
        // Console itself reads the local actor buffer and would succeed even
        // when its selected tab vanished. Readiness must propagate the cause.
        let failed = err(
            &b,
            json!({ "action": "console", "tab": 1,
            "timeout_ms": 200, "wait_for": { "text": "ready" } }),
        )
        .await;
        if close_transport {
            assert!(
                failed.text.contains("the browser closed the connection"),
                "{}",
                failed.text
            );
        } else {
            assert!(failed.text.contains("no such frame"), "{}", failed.text);
        }
        assert!(
            !failed.text.contains("readiness: redirecting"),
            "{}",
            failed.text
        );
        assert!(!failed.text.contains("timed_out: true"), "{}", failed.text);
        assert_eq!(
            fake.last_params("script.evaluate")["target"]["context"],
            "tab-2"
        );
    }
}

#[tokio::test]
async fn readiness_retries_identifiable_realm_replacement() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    fake.tweak(|b| {
        b.error_once_on = Some("script.evaluate".into());
        b.error_kind = "no such realm".into();
    });
    let done = ok(
        &b,
        json!({ "action": "console", "timeout_ms": 500,
        "wait_for": { "text": "ready" } }),
    )
    .await;
    assert!(
        done.text.contains("readiness: ready; timed_out: false"),
        "{}",
        done.text
    );
    let observations = fake
        .params_of("script.evaluate")
        .into_iter()
        .filter(|params| {
            params["expression"]
                .as_str()
                .is_some_and(|expr| expr.contains("const __bruhReadiness = true"))
        })
        .count();
    assert_eq!(observations, 2, "realm replacement was not retried");
}

#[tokio::test]
async fn zero_readiness_budget_preserves_actions_but_sends_no_observations() {
    let fake = Fake::start().await;
    let b = fake.browser();
    let navigation = ok(
        &b,
        json!({ "action": "navigate", "url": "https://zero-budget.example/",
        "timeout_ms": 0, "wait_for": { "text": "ready" }, "screenshot": false }),
    )
    .await;
    assert!(
        navigation
            .text
            .starts_with("navigated to https://zero-budget.example/\n"),
        "{}",
        navigation.text
    );
    assert!(
        navigation
            .text
            .contains("readiness: loading; timed_out: true"),
        "{}",
        navigation.text
    );
    assert_eq!(
        fake.last_params("browsingContext.navigate")["url"],
        "https://zero-budget.example/"
    );
    assert!(
        navigation
            .text
            .contains("url: https://zero-budget.example/"),
        "{}",
        navigation.text
    );
    let clicked = ok(
        &b,
        json!({ "action": "click", "x": 3, "y": 4,
        "timeout_ms": 0, "wait_for": { "text": "ready" }, "screenshot": false }),
    )
    .await;
    assert!(
        clicked.text.starts_with("clicked (3, 4)"),
        "{}",
        clicked.text
    );
    assert!(
        clicked.text.contains("readiness: loading; timed_out: true"),
        "{}",
        clicked.text
    );
    assert_eq!(
        fake.count_of("input.performActions"),
        1,
        "zero budget skipped the action"
    );
    for result in [&navigation, &clicked] {
        assert!(
            result
                .text
                .contains("readiness deadline reached; last_observed_condition: unobserved"),
            "{}",
            result.text
        );
        assert!(
            !result.text.contains("wait_for not satisfied"),
            "{}",
            result.text
        );
    }
    assert!(
        !fake
            .params_of("script.evaluate")
            .iter()
            .any(|params| params["expression"]
                .as_str()
                .is_some_and(|expression| expression.contains("const __bruhReadiness = true"))),
        "zero observation budget performed a readiness evaluation or used the default budget"
    );
}

#[tokio::test]
async fn matched_condition_blocked_by_busy_state_has_a_neutral_timeout_diagnostic() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    let samples = 100;
    fake.tweak(|b| {
        b.page_text = "ready".into();
        b.readiness_samples = vec![
            json!({
                "url": "https://busy.example/", "ready_state": "interactive",
                "content": true, "busy": true, "redirect": false, "matched": true,
                "quiet_ms": 10000, "age_ms": 10000,
            });
            samples
        ]
        .into();
    });
    let done = ok(
        &b,
        json!({ "action": "text", "wait_for": { "text": "ready" }, "timeout_ms": 200 }),
    )
    .await;
    assert!(
        done.text.contains("readiness: loading; timed_out: true"),
        "{}",
        done.text
    );
    assert!(done.text.contains("page text:\nready"), "{}", done.text);
    assert!(
        done.text
            .contains("readiness deadline reached; last_observed_condition: matched"),
        "{}",
        done.text
    );
    assert!(
        !done.text.contains("wait_for not satisfied"),
        "{}",
        done.text
    );
    let remaining = fake.behaviour.lock().unwrap().readiness_samples.len();
    assert!(
        remaining > 0 && remaining < samples,
        "did not observe matched=true,busy=true samples: {remaining} remaining"
    );
    let observations = fake
        .params_of("script.evaluate")
        .into_iter()
        .filter(|params| {
            params["expression"]
                .as_str()
                .is_some_and(|expression| expression.contains("const __bruhReadiness = true"))
        })
        .count();
    assert_eq!(observations, samples - remaining);
}

#[tokio::test]
async fn explicit_input_readiness_skips_legacy_loading_and_churning_waits() {
    use std::time::Duration;
    for zero_budget in [false, true] {
        let fake = Fake::start().await;
        let b = fake.browser().with_load_wait(Duration::from_secs(30));
        ok(&b, json!({ "action": "screenshot" })).await;
        fake.seen.lock().unwrap().clear();
        fake.tweak(|b| {
            // The legacy load path never becomes complete; the legacy DOM
            // waiter never returns. Neither is allowed on this input path.
            b.loading_for = usize::MAX;
            b.stall_legacy_settle = true;
            b.readiness_samples = [json!({
                "url": "https://explicit.example/", "ready_state": "interactive",
                "content": true, "busy": false, "redirect": false, "matched": true,
                "quiet_ms": 10000, "age_ms": 10000,
                "elements": ["button \"Explicit result\" [ref_0]"],
            })]
            .into();
        });
        let mut action = json!({ "action": "click", "x": 3, "y": 4,
            "screenshot": false, "timeout_ms": if zero_budget { 0 } else { 500 } });
        if !zero_budget {
            action["wait_for"] = json!({ "text": "Explicit result" });
        }
        // A watchdog catches forbidden legacy I/O without claiming that total
        // Browser call duration is part of the readiness-observation budget.
        let done = tokio::time::timeout(Duration::from_secs(2), ok(&b, action))
            .await
            .expect("explicit input entered a legacy loading/churning wait");
        assert!(done.text.starts_with("clicked (3, 4)"), "{}", done.text);
        assert_eq!(fake.count_of("input.performActions"), 1);
        let expected = if zero_budget {
            "readiness: loading; timed_out: true"
        } else {
            "readiness: ready; timed_out: false"
        };
        assert!(done.text.contains(expected), "{}", done.text);
        if !zero_budget {
            assert!(
                done.text.contains("button \"Explicit result\""),
                "{}",
                done.text
            );
        }
        let evaluations = fake.params_of("script.evaluate");
        let expressions = evaluations
            .iter()
            .filter_map(|params| params["expression"].as_str())
            .collect::<Vec<_>>();
        let readiness_count = expressions
            .iter()
            .filter(|expression| expression.contains("const __bruhReadiness = true"))
            .count();
        assert_eq!(readiness_count, usize::from(!zero_budget));
        let legacy = expressions
            .iter()
            .filter(|expression| {
                !expression.contains("const __bruhReadiness = true")
                    && (**expression == "document.readyState"
                        || expression.contains("__bruhDomWatch"))
            })
            .collect::<Vec<_>>();
        assert!(
            legacy.is_empty(),
            "explicit readiness ran pre/post legacy watcher or polling: {legacy:?}"
        );
    }
}

#[tokio::test]
async fn readiness_budget_bounds_a_stalled_protocol_observation() {
    use std::time::Duration;
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    let observed = Arc::new(tokio::sync::Notify::new());
    fake.tweak(|b| {
        b.stall_readiness = true;
        b.readiness_seen = Some(observed.clone());
    });
    let action = ok(
        &b,
        json!({ "action": "text", "timeout_ms": 100,
        "wait_for": { "text": "ready" } }),
    );
    tokio::pin!(action);
    tokio::select! {
        _ = observed.notified() => {},
        result = &mut action => panic!("returned without observing readiness: {}", result.text),
        _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("no readiness evaluation sent"),
    }
    // No readiness reply will ever arrive. The observation deadline, not the
    // actor's much longer protocol timeout, must release this Browser call.
    let done = tokio::time::timeout(Duration::from_secs(2), &mut action)
        .await
        .expect("readiness waited for stalled protocol I/O past its budget");
    assert!(done.text.contains("timed_out: true"), "{}", done.text);
    assert!(done.text.contains("page text:"), "{}", done.text);
    let observations = fake
        .params_of("script.evaluate")
        .into_iter()
        .filter(|params| {
            params["expression"]
                .as_str()
                .is_some_and(|expr| expr.contains("const __bruhReadiness = true"))
        })
        .count();
    assert_eq!(
        observations, 1,
        "stalled observation was not bounded by the remaining budget"
    );
    // Abandoning that pending evaluation must not wedge later actor commands.
    ok(&b, json!({ "action": "eval", "script": "document.title" })).await;
}

#[tokio::test]
async fn readiness_gets_a_fresh_observation_budget_after_navigation_reply() {
    use std::time::Duration;
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    let navigation_seen = Arc::new(tokio::sync::Notify::new());
    let reply_gate = Arc::new(tokio::sync::Notify::new());
    fake.tweak(|b| {
        b.navigation_seen = Some(navigation_seen.clone());
        b.navigation_reply_gate = Some(reply_gate.clone());
        // The first post-navigation observation cannot satisfy the condition.
        // A second sample proves the budget was not consumed by navigation.
        b.readiness_unmatched_for = 1;
    });
    let action = ok(
        &b,
        json!({ "action": "navigate", "url": "https://slow.example/",
        "timeout_ms": 500, "wait_for": { "text": "ready" }, "screenshot": false }),
    );
    tokio::pin!(action);
    tokio::select! {
        _ = navigation_seen.notified() => {},
        result = &mut action => panic!("returned before navigation was observed: {}", result.text),
        _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("no navigation sent"),
    }
    // Navigation remains in flight for twice the observation budget. That
    // budget is not a timeout for the initial protocol navigation command.
    assert!(
        tokio::time::timeout(Duration::from_millis(1000), &mut action)
            .await
            .is_err(),
        "observation timeout incorrectly cancelled navigation"
    );
    assert!(
        !fake
            .params_of("script.evaluate")
            .iter()
            .any(|params| params["expression"]
                .as_str()
                .is_some_and(|expr| expr.contains("const __bruhReadiness = true"))),
        "readiness was observed before the navigation reply"
    );
    reply_gate.notify_one();
    let done = tokio::time::timeout(Duration::from_secs(2), &mut action)
        .await
        .expect("post-navigation readiness never completed");
    assert!(
        done.text.contains("readiness: ready; timed_out: false"),
        "{}",
        done.text
    );
    let observations = fake
        .params_of("script.evaluate")
        .into_iter()
        .filter(|params| {
            params["expression"]
                .as_str()
                .is_some_and(|expr| expr.contains("const __bruhReadiness = true"))
        })
        .count();
    assert_eq!(
        observations, 2,
        "no fresh post-navigation observation budget"
    );
}

#[tokio::test]
async fn targeted_console_keeps_tabs_descendants_and_dialogs_isolated() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.extra_tabs = vec!["https://second.example/".into()]);
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    ok(&b, json!({ "action": "console" })).await;
    let created = |context: &str, parent: &str| {
        json!({
            "type": "event", "method": "browsingContext.contextCreated",
            "params": { "context": context, "parent": parent, "url": "about:blank" },
        })
    };
    let log = |context: &str, text: &str| {
        json!({
            "type": "event", "method": "log.entryAdded",
            "params": { "level": "log", "text": text, "source": { "context": context } },
        })
    };
    let dialog = |context: &str, text: &str| {
        json!({
            "type": "event", "method": "browsingContext.userPromptOpened",
            "params": { "context": context, "type": "alert", "message": text },
        })
    };
    fake.tweak(|b| {
        b.events = vec![
            created("frame-1", "tab-1"),
            created("frame-2", "tab-2"),
            created("nested-2", "frame-2"),
            log("tab-1", "first-top"),
            log("frame-2", "second-frame"),
            dialog("frame-1", "first-dialog"),
            log("tab-2", "second-top"),
            log("frame-1", "first-frame"),
            log("nested-2", "second-nested"),
            dialog("nested-2", "second-dialog"),
            log("unrelated-context", "unknown-source"),
        ]
    });
    let second = ok(&b, json!({ "action": "console", "tab": 1 })).await;
    for message in [
        "second-frame",
        "second-top",
        "second-nested",
        "second-dialog",
    ] {
        assert!(
            second.text.contains(message),
            "missing {message}: {}",
            second.text
        );
    }
    assert!(!second.text.contains("first-"), "{}", second.text);
    assert!(!second.text.contains("unknown-source"), "{}", second.text);
    assert!(second.text.find("second-frame") < second.text.find("second-top"));
    assert!(second.text.find("second-top") < second.text.find("second-nested"));
    let first = ok(&b, json!({ "action": "console" })).await;
    for message in ["first-top", "first-frame", "first-dialog"] {
        assert!(
            first.text.contains(message),
            "missing {message}: {}",
            first.text
        );
    }
    assert!(!first.text.contains("second-"), "{}", first.text);
    assert!(!first.text.contains("unknown-source"), "{}", first.text);
    for tab in [1, 0] {
        let drained = ok(&b, json!({ "action": "console", "tab": tab })).await;
        assert!(drained.text.contains("nothing logged"), "{}", drained.text);
    }
    fake.tweak(|b| b.events = vec![log("frame-2", "second-next"), log("frame-1", "first-next")]);
    let first = ok(&b, json!({ "action": "console", "tab": 0 })).await;
    assert!(first.text.contains("first-next"), "{}", first.text);
    assert!(!first.text.contains("second-next"), "{}", first.text);
    let second = ok(&b, json!({ "action": "console", "tab": 1 })).await;
    assert!(second.text.contains("second-next"), "{}", second.text);
    assert!(!second.text.contains("first-next"), "{}", second.text);
    assert_eq!(fake.count_of("browsingContext.handleUserPrompt"), 2);
}

/// A page can tell the console is recorded: Firefox then runs the getters of
/// every value it logs. So recording starts with the first check, and says so.
#[tokio::test]
async fn console_recording_starts_with_the_first_check() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;
    assert_eq!(fake.count_of("session.subscribe"), 1);

    let first = ok(&b, json!({ "action": "console" })).await;
    assert!(
        first.text.contains("recording started with this check"),
        "{}",
        first.text
    );
    assert_eq!(
        fake.last_params("session.subscribe")["events"],
        json!(["log.entryAdded"])
    );
    ok(&b, json!({ "action": "console" })).await;
    assert_eq!(fake.count_of("session.subscribe"), 2, "subscribed once");
}

#[tokio::test]
async fn console_output_arrives_unasked_and_drains_once() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "console" })).await;
    fake.tweak(|b| {
        b.events = vec![
            json!({ "type": "event", "method": "log.entryAdded",
                    "params": { "level": "error", "text": "boom", "source": { "context": "tab-1" } } }),
            json!({ "type": "event", "method": "log.entryAdded",
                    "params": { "level": "warn", "text": "careful", "source": { "context": "tab-1" } } }),
        ]
    });

    // The events ride along with the next command, before its reply.
    ok(&b, json!({ "action": "screenshot" })).await;

    let console = ok(&b, json!({ "action": "console" })).await;
    assert!(console.text.contains("[error] boom"), "{}", console.text);
    assert!(console.text.contains("[warn] careful"), "{}", console.text);

    let again = ok(&b, json!({ "action": "console" })).await;
    assert!(again.text.contains("nothing logged"), "{}", again.text);
}

/// A refused command is data the model can act on, and the browser is still
/// there afterwards.
#[tokio::test]
async fn a_refused_command_is_reported_and_the_session_survives() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.error_on = Some("input.performActions".into()));
    let b = fake.browser();

    let failed = err(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(
        failed.text.contains("unsupported operation"),
        "{}",
        failed.text
    );
    assert!(failed.text.contains("refused"), "{}", failed.text);

    fake.tweak(|b| b.error_on = None);
    ok(&b, json!({ "action": "text" })).await;
    assert_eq!(fake.count_of("session.new"), 1, "the browser was restarted");
}

#[tokio::test]
async fn a_script_that_throws_reports_the_pages_own_message() {
    let fake = Fake::start().await;
    let b = fake.browser();

    let failed = err(
        &b,
        json!({ "action": "eval", "script": "nope.not.a.thing" }),
    )
    .await;

    assert!(failed.text.contains("ReferenceError"), "{}", failed.text);
    ok(&b, json!({ "action": "text" })).await;
}

/// The click landed. Failing the call because the picture of it failed invites
/// a second click, and a second click is not a retry.
#[tokio::test]
async fn a_failed_screenshot_does_not_undo_the_action_it_followed() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.screenshot = None);
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "click", "x": 7, "y": 8 })).await;
    assert!(done.text.contains("clicked (7, 8)"), "{}", done.text);
    assert!(done.text.contains("screenshot failed"), "{}", done.text);
    assert!(done.images.is_empty());

    // But when the screenshot *was* the request, failing it is failing.
    let failed = err(&b, json!({ "action": "screenshot" })).await;
    assert!(
        failed.text.contains("unable to capture screen"),
        "{}",
        failed.text
    );
}

/// The URL line is a courtesy. A page that cannot run a script still gets an
/// answer, because the action already happened.
#[tokio::test]
async fn an_action_still_succeeds_when_the_page_will_not_say_where_it_is() {
    let fake = Fake::start().await;
    let b = fake.browser();
    // The initial about:blank realm is askable; only the subsequent page refuses.
    ok(&b, json!({ "action": "text" })).await;
    fake.tweak(|b| b.error_on = Some("script.evaluate".into()));

    let started = std::time::Instant::now();
    let done = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;

    assert!(done.text.contains("clicked (1, 1)"), "{}", done.text);
    assert!(!done.text.contains("url:"), "{}", done.text);
    assert_eq!(done.images.len(), 1, "the screenshot was lost with the url");
    // And a page that cannot answer must not buy the patience owed to a page
    // that said it was loading: a few tries, not the whole deadline.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "an unaskable page cost {:?} per action",
        started.elapsed()
    );
}

/// The most common thing a click does is load a page. Photographing the
/// outgoing page tells the model its click did nothing, which is the one lie
/// that makes it click twice.
#[tokio::test]
async fn an_action_that_navigates_is_photographed_after_the_page_loads() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    fake.tweak(|b| b.loading_for = 3);
    let done = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert_eq!(done.images.len(), 1);

    // The screenshot came after the page said it had finished: at least four
    // readyState questions (three `loading`, one `complete`) precede it.
    let order = fake.methods();
    let shot_at = order
        .iter()
        .rposition(|m| m == "browsingContext.captureScreenshot")
        .expect("no screenshot");
    let asked = order[..shot_at]
        .iter()
        .filter(|m| *m == "script.evaluate")
        .count();
    assert!(
        asked >= 4,
        "photographed after only {asked} checks: {order:?}"
    );
}

/// A page that never finishes loading must not hold the call open forever.
#[tokio::test]
async fn a_page_that_never_finishes_loading_is_photographed_anyway() {
    let fake = Fake::start().await;
    let b = fake
        .browser()
        // The deadline is the thing under test, not its length.
        .with_load_wait(std::time::Duration::from_millis(500));
    ok(&b, json!({ "action": "screenshot" })).await;

    fake.tweak(|b| b.loading_for = usize::MAX);

    let started = std::time::Instant::now();
    let done = ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;

    assert_eq!(done.images.len(), 1, "gave up without a screenshot");
    // The deadline, not the page, is what ends the wait.
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(400),
        "did not wait at all: {:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "waited {:?}",
        started.elapsed()
    );
}

/// An unanswered protocol question is not permission to exceed the enclosing
/// load-observation budget. A successful input may already have navigated; the
/// subsequent best-effort load check must not borrow BiDi's default 30 seconds.
#[tokio::test]
async fn default_click_load_observation_is_bounded_even_when_bidi_never_answers() {
    use std::time::Duration;

    let fake = Fake::start().await;
    let b = fake.browser().with_load_wait(Duration::from_millis(200));
    ok(
        &b,
        json!({"action":"navigate", "url":"https://shop.example/", "screenshot":false}),
    )
    .await;
    let observed = Arc::new(tokio::sync::Notify::new());
    fake.tweak(|b| {
        b.ref_at.2 = "link \"SHOP 店舗の詳細\"".into();
        b.url = "https://shop.example/pages/shop?utm_source=landing&utm_content=shop".into();
        b.title = "Shop details arrived".into();
        b.page_elements = vec!["button \"Shop details arrived\" [ref_1]".into()];
        b.stall_load_observation = true;
        b.load_observation_seen = Some(observed.clone());
    });
    let action = ok(
        &b,
        json!({"action":"click", "ref":"ref_0", "screenshot":false}),
    );
    tokio::pin!(action);
    tokio::select! {
        _ = observed.notified() => {},
        done = &mut action => panic!("click never attempted its load observation: {}", done.text),
        _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("no load observation sent"),
    }
    // The load wait is configured, not a per-call timeout_ms: this exercises
    // default input's legacy branch, not explicit readiness. The broad outer
    // bound exposes a stuck 30s eval without making the suite wait 30 seconds.
    let done = tokio::time::timeout(Duration::from_secs(2), &mut action)
        .await
        .expect("default click's load observation exceeded its 200ms budget while BiDi withheld document.readyState");
    assert!(
        done.text
            .contains("/pages/shop?utm_source=landing&utm_content=shop"),
        "{}",
        done.text
    );
    assert!(done.text.contains("Shop details arrived"), "{}", done.text);
    assert!(done.images.is_empty(), "{}", done.text);
    assert!(
        !done.text.contains("readiness:"),
        "default click changed readiness semantics: {}",
        done.text
    );
    ok(&b, json!({"action":"close"})).await;
}

/// Both the pre-input watcher and post-input DOM wait are best effort, bounded
/// by DOM settling rather than the much longer general BiDi command timeout.
#[tokio::test]
async fn default_click_dom_settling_is_bounded_even_when_bidi_never_answers() {
    use std::time::Duration;

    for arm in [false, true] {
        let fake = Fake::start().await;
        let b = fake.browser();
        ok(&b, json!({"action":"screenshot", "screenshot":false})).await;
        let observed = Arc::new(tokio::sync::Notify::new());
        fake.tweak(|b| {
            b.stall_legacy_settle = !arm;
            b.legacy_settle_seen = (!arm).then(|| observed.clone());
            b.stall_legacy_arm = arm;
            b.legacy_arm_seen = arm.then(|| observed.clone());
        });
        let action = ok(
            &b,
            json!({"action":"click", "ref":"ref_0", "screenshot":false}),
        );
        tokio::pin!(action);
        tokio::select! {
            _ = observed.notified() => {},
            done = &mut action => panic!("click never attempted DOM settling (arm={arm}): {}", done.text),
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("no DOM-settling evaluation (arm={arm})"),
        }
        // The documented 3s churn cap includes a polling interval and bounded
        // paint wait. Five seconds leaves scheduling slack without tolerating
        // the protocol's 30s timeout, and is not an exact wall-clock assertion.
        let done = tokio::time::timeout(Duration::from_secs(5), &mut action)
            .await
            .unwrap_or_else(|_| panic!("default click exceeded bounded DOM settling while BiDi withheld its evaluation (arm={arm})"));
        assert_eq!(fake.count_of("input.performActions"), 1);
        assert!(done.text.starts_with("clicked ref_0"), "{}", done.text);
        assert!(done.images.is_empty(), "{}", done.text);
        assert!(!done.text.contains("readiness:"), "{}", done.text);
        ok(&b, json!({"action":"close"})).await;
    }
}

/// And a click that changes nothing must not pay for a page load.
#[tokio::test]
async fn an_action_that_does_not_navigate_is_not_slowed_down() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    let started = std::time::Instant::now();
    ok(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;

    // The fixed settle, and nothing beyond it.
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1200),
        "a click on a settled page took {:?}",
        started.elapsed()
    );
}

/// A screenshot is big enough for a peer to split, and a client that treats
/// every frame as a message parses half a document.
#[tokio::test]
async fn a_reply_split_across_frames_is_reassembled() {
    let fake = Fake::start().await;
    // Valid base64 of a few hundred kilobytes: not a PNG, so the reported size
    // falls back to the viewport, which is the other branch worth covering.
    let big = "QUJD".repeat(80_000);
    fake.tweak(|b| {
        b.fragment = true;
        b.screenshot = Some(big.clone());
        // Verbatim, because this test is about the frame boundaries and
        // compares byte for byte.
        b.vary_shots = false;
    });
    let b = fake.browser();

    let done = ok(&b, json!({ "action": "screenshot" })).await;

    assert_eq!(
        done.images[0].data.len(),
        big.len(),
        "the image came back short"
    );
    assert_eq!(done.images[0].data, big);
    // No IHDR to read, so the configured viewport is what it reports.
    assert!(done.text.contains("(1280x800)"), "{}", done.text);
}

/// A browser that goes away mid-command is reported, and the next call starts
/// another one rather than failing forever.
#[tokio::test]
async fn a_browser_that_hangs_up_is_replaced_on_the_next_call() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.hang_up_on = Some("input.performActions".into()));
    let b = fake.browser();

    let failed = err(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(
        failed.text.contains("browser"),
        "unhelpful message: {}",
        failed.text
    );

    fake.tweak(|b| b.hang_up_on = None);
    ok(&b, json!({ "action": "text" })).await;

    assert_eq!(
        fake.count_of("session.new"),
        2,
        "the dead session was reused"
    );
    assert_eq!(fake.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn closing_shuts_the_browser_down_and_the_next_call_starts_another() {
    let fake = Fake::start().await;
    let b = fake.browser();

    ok(&b, json!({ "action": "screenshot" })).await;
    let pid: u32 = std::fs::read_to_string(fake.pidfile())
        .expect("no pidfile was written")
        .trim()
        .parse()
        .unwrap();
    assert!(alive(pid), "the browser was never running");

    let closed = ok(&b, json!({ "action": "close" })).await;
    assert_eq!(closed.text, "browser closed");

    // Killed, and the pidfile with it. The profile (which holds the pidfile)
    // is removed by a background task once the process group has exited, so
    // wait for that rather than assuming it has already happened.
    let pidfile = fake.pidfile();
    for _ in 0..250 {
        if !alive(pid) && !pidfile.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!alive(pid), "the browser process outlived the session");
    assert!(!pidfile.exists(), "the pidfile was left behind");

    ok(&b, json!({ "action": "screenshot" })).await;
    assert_eq!(fake.count_of("session.new"), 2);
}

/// Dropping the tool is the path a finished bruh takes, and the browser must
/// not survive it.
#[tokio::test]
async fn dropping_the_tool_kills_the_browser() {
    let fake = Fake::start().await;
    let pid = {
        let b = fake.browser();
        ok(&b, json!({ "action": "screenshot" })).await;
        std::fs::read_to_string(fake.pidfile())
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap()
    };

    for _ in 0..100 {
        if !alive(pid) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!alive(pid), "the browser outlived the tool that owned it");
}

/// A browser that never announces a port must fail with what it printed, not
/// with a timeout the user cannot diagnose.
#[tokio::test]
async fn a_browser_that_exits_reports_what_it_said() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("firefox");
    std::fs::write(
        &script,
        "#!/bin/sh\necho 'Error: no display available' >&2\nexit 3\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let b = Browser::at(script)
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));

    let failed = err(&b, json!({ "action": "screenshot" })).await;

    assert!(
        failed.text.contains("no display available"),
        "{}",
        failed.text
    );
    assert!(failed.text.contains("exited"), "{}", failed.text);
    for _ in 0..100 {
        if !std::fs::read_dir(dir.path()).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("profile-session-")
        }) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!std::fs::read_dir(dir.path()).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("profile-session-")
    }));
}

/// Registering a browser for an agent is not a request to open one. This also
/// holds when agents fork agents, or close an unused browser.
#[tokio::test]
async fn forks_and_closing_unused_browsers_have_no_launch_side_effects() {
    let fake = Fake::start().await;
    let root = fake.browser();
    let child = root.fork();
    let sibling = root.fork();
    let grandchild = child.fork();
    let tool_child = root
        .fork_for_agent("child")
        .expect("browser tools must fork");

    assert_eq!(fake.connections.load(Ordering::SeqCst), 0);
    assert!(fake.methods().is_empty());
    assert_eq!(std::fs::read_dir(fake.dir.path()).unwrap().count(), 1);
    assert!(!fake.dir.path().join("profile").exists());
    assert!(!fake.dir.path().join("shots").exists());

    for browser in [&root, &child, &sibling, &grandchild] {
        let closed = ok(browser, json!({ "action": "close" })).await;
        assert_eq!(closed.text, "no browser was open");
    }
    match tool_child.run(json!({ "action": "close" }), &ctx()).await {
        ToolOut::Done(done) => {
            assert!(!done.is_error, "{}", done.text);
            assert_eq!(done.text, "no browser was open");
        }
        ToolOut::Deferred(_) => panic!("closing an unused browser deferred"),
    }
    drop((root, child, sibling, grandchild, tool_child));

    assert_eq!(fake.connections.load(Ordering::SeqCst), 0);
    assert!(fake.methods().is_empty());
    assert_eq!(
        std::fs::read_dir(fake.dir.path()).unwrap().count(),
        1,
        "only the fake's port file should exist: no profiles or screenshots"
    );
}

/// A fork keeps launch configuration, not the running browser's tab, resized
/// coordinate space, launch overrides, or already-delivered images and refs.
#[tokio::test]
async fn forking_a_running_browser_starts_with_configuration_and_empty_caches() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.vary_shots = false;
        b.extra_tabs = vec!["https://second.example/".into()];
    });
    let root = fake.browser().with_viewport(800, 600);
    let first = ok(
        &root,
        json!({ "action": "click", "x": 1, "y": 1, "headless": false }),
    )
    .await;
    assert_eq!(first.images.len(), 1);
    assert!(first.text.contains("elements:"), "{}", first.text);
    assert!(!fake.launched_headless());
    ok(
        &root,
        json!({ "action": "set_viewport", "viewport": "1920x1080", "screenshot": false }),
    )
    .await;
    ok(
        &root,
        json!({ "action": "tab", "index": 1, "screenshot": false }),
    )
    .await;
    let parent_frame = ok(
        &root,
        json!({ "action": "click", "tab": 1, "x": 2, "y": 2 }),
    )
    .await;
    assert_eq!(parent_frame.images.len(), 1);
    assert!(
        !parent_frame.text.contains("elements:"),
        "{}",
        parent_frame.text
    );
    assert_eq!(fake.last_params("input.performActions")["context"], "tab-2");
    let entries_before_fork = std::fs::read_dir(fake.dir.path()).unwrap().count();

    let child = root.fork();
    assert_eq!(fake.connections.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_dir(fake.dir.path()).unwrap().count(),
        entries_before_fork
    );
    let child_frame = ok(&child, json!({ "action": "click", "x": 3, "y": 3 })).await;
    assert_eq!(fake.connections.load(Ordering::SeqCst), 2);
    assert!(
        fake.launched_headless(),
        "inherited the parent's runtime override"
    );
    let pinned = fake.last_params("browsingContext.setViewport");
    assert_eq!(pinned["context"], "tab-1");
    assert_eq!(pinned["viewport"], Value::Null);
    assert_eq!(pinned["devicePixelRatio"], 1.0);
    assert_eq!(fake.last_params("input.performActions")["context"], "tab-1");
    assert_eq!(
        child_frame.images.len(),
        1,
        "inherited the parent's image cache"
    );
    assert!(
        child_frame.text.contains("elements:"),
        "{}",
        child_frame.text
    );

    let shot_path = |done: &Done| {
        PathBuf::from(
            done.text
                .lines()
                .find_map(|line| line.strip_prefix("screenshot: "))
                .expect(&done.text)
                .split(" (")
                .next()
                .unwrap(),
        )
    };
    let child_path = shot_path(&child_frame);
    assert!(child_path.starts_with(fake.dir.path().join("shots")));
    assert_ne!(
        child_path,
        shot_path(&first),
        "the child's image overwrote the parent's"
    );
    assert_ne!(child_path, shot_path(&parent_frame));
    assert_eq!(
        std::fs::read(child_path).unwrap(),
        base64_decode(&child_frame.images[0].data)
    );

    for browser in [&child, &root] {
        let tab = usize::from(std::ptr::eq(browser, &root));
        let again = ok(
            browser,
            json!({ "action": "click", "tab": tab, "x": 4, "y": 4 }),
        )
        .await;
        assert!(again.images.is_empty(), "{}", again.text);
        assert!(again.text.contains("unchanged"), "{}", again.text);
        assert!(!again.text.contains("elements:"), "{}", again.text);
    }
    assert_eq!(fake.last_params("input.performActions")["context"], "tab-2");
    assert_eq!(fake.count_of("session.new"), 2);
}

/// Closing or dropping one fork owns only its own process and profile. The
/// parent and another fork must keep their original live sessions.
#[tokio::test]
async fn closing_and_dropping_a_fork_leave_parent_and_sibling_running() {
    let fake = Fake::start().await;
    let root = fake.browser();
    let child = root.fork();
    let sibling = root.fork();
    let mut profiles = Vec::new();
    let mut pids = Vec::new();
    for (index, browser) in [&root, &child, &sibling].into_iter().enumerate() {
        ok(browser, json!({ "action": "text" })).await;
        assert_eq!(fake.connections.load(Ordering::SeqCst), index + 1);
        let profile = fake.launched_profile();
        pids.push(
            std::fs::read_to_string(profile.join("bruh.pid"))
                .unwrap()
                .trim()
                .parse::<u32>()
                .unwrap(),
        );
        profiles.push(profile);
    }
    assert_ne!(profiles[0], profiles[1]);
    assert_ne!(profiles[0], profiles[2]);
    assert_ne!(profiles[1], profiles[2]);

    ok(&child, json!({ "action": "close" })).await;
    for _ in 0..100 {
        if !alive(pids[1]) && !profiles[1].exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!alive(pids[1]), "the closed fork's process survived");
    assert!(!profiles[1].exists());
    for index in [0, 2] {
        assert!(
            alive(pids[index]),
            "closing the fork killed another browser"
        );
        assert!(profiles[index].exists());
    }
    for browser in [&root, &sibling] {
        ok(browser, json!({ "action": "text" })).await;
    }
    assert_eq!(fake.count_of("session.new"), 3);

    ok(&child, json!({ "action": "text" })).await;
    let reopened = fake.launched_profile();
    let reopened_pid = std::fs::read_to_string(reopened.join("bruh.pid"))
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    drop(child);
    for _ in 0..100 {
        if !alive(reopened_pid) && !reopened.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!alive(reopened_pid), "the dropped fork's process survived");
    assert!(!reopened.exists());
    for index in [0, 2] {
        assert!(
            alive(pids[index]),
            "dropping the fork killed another browser"
        );
        assert!(profiles[index].exists());
    }
    for browser in [&root, &sibling] {
        ok(browser, json!({ "action": "text" })).await;
    }
    assert_eq!(fake.count_of("session.new"), 4);
}

/// Even two tools in one bruh process get independent copies of the same
/// logins. Neither needs to wait for the other browser to close.
#[tokio::test]
async fn concurrent_browsers_clone_the_base_and_refresh_only_on_reopen() {
    let fake = Fake::start().await;
    let base = fake.dir.path().join("profile");
    std::fs::create_dir(&base).unwrap();
    std::fs::write(base.join("cookies.sqlite"), "original-login").unwrap();
    // A live old-version browser lock is not cloned or used for fallback.
    std::os::unix::fs::symlink(
        format!("127.0.0.1:+{}", std::process::id()),
        base.join("lock"),
    )
    .unwrap();
    let a = fake.browser();
    let b = a.fork();
    assert_eq!(fake.connections.load(Ordering::SeqCst), 0);
    assert!(!fake.dir.path().join("launched-profile").exists());
    assert!(!fake.dir.path().join("shots").exists());
    assert_eq!(
        std::fs::read_dir(fake.dir.path()).unwrap().count(),
        2,
        "constructing and forking cloned the base before either was used"
    );
    let (first, second) = tokio::join!(
        ok(&a, json!({ "action": "text" })),
        ok(&b, json!({ "action": "text" })),
    );
    assert!(first.text.contains("private copy"), "{}", first.text);
    assert!(second.text.contains("private copy"), "{}", second.text);
    let profiles: Vec<_> = std::fs::read_dir(fake.dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("bruh.pid").exists())
        .collect();
    assert_eq!(profiles.len(), 2);
    assert_eq!(fake.count_of("session.new"), 2);
    for profile in &profiles {
        assert_ne!(profile, &base);
        assert_eq!(
            std::fs::read_to_string(profile.join("cookies.sqlite")).unwrap(),
            "original-login"
        );
        assert!(!profile.join("lock").exists());
    }
    std::fs::write(profiles[0].join("cookies.sqlite"), "session-only-login").unwrap();
    assert_eq!(
        std::fs::read_to_string(profiles[1].join("cookies.sqlite")).unwrap(),
        "original-login"
    );
    assert_eq!(
        std::fs::read_to_string(base.join("cookies.sqlite")).unwrap(),
        "original-login"
    );

    std::fs::remove_file(base.join("lock")).unwrap();
    let source = fake.dir.path().join("real");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("cookies.sqlite"), "refreshed-login").unwrap();
    bruh_browser::profiles::copy_into(&source, &base).unwrap();
    assert_eq!(
        std::fs::read_to_string(profiles[1].join("cookies.sqlite")).unwrap(),
        "original-login"
    );
    ok(&a, json!({ "action": "close" })).await;
    // The other browser stays alive and uses its old snapshot.
    let next = ok(&b, json!({ "action": "text" })).await;
    assert!(!next.text.contains("private copy"));
    ok(&a, json!({ "action": "text" })).await;
    assert_eq!(
        std::fs::read_to_string(fake.launched_profile().join("cookies.sqlite")).unwrap(),
        "refreshed-login"
    );
    ok(&a, json!({ "action": "close" })).await;
    ok(&b, json!({ "action": "close" })).await;
    for _ in 0..100 {
        if profiles.iter().all(|p| !p.exists()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(profiles.iter().all(|p| !p.exists()));
    assert_eq!(
        std::fs::read_to_string(base.join("cookies.sqlite")).unwrap(),
        "refreshed-login"
    );
}

#[tokio::test]
async fn launching_prepares_only_the_private_profile_directory() {
    let fake = Fake::start().await;
    let b = fake.browser();
    ok(&b, json!({ "action": "screenshot" })).await;

    assert!(!fake.dir.path().join("profile").exists());
    let profile = fake.launched_profile();
    let prefs = std::fs::read_to_string(profile.join("user.js")).expect("no user.js");
    assert!(prefs.contains("aboutwelcome"), "{prefs}");
    drop(b);
    for _ in 0..100 {
        if !profile.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!profile.exists());
}

#[tokio::test]
async fn a_cancelled_launch_kills_the_process_and_removes_its_clone() {
    let fake = Fake::start().await;
    std::fs::write(fake.dir.path().join("silent"), "").unwrap();
    let b = fake.browser();
    let starting = tokio::spawn(async move { ok(&b, json!({ "action": "text" })).await });
    for _ in 0..100 {
        if fake.dir.path().join("launched-profile").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let profile = fake.launched_profile();
    let pid: u32 = std::fs::read_to_string(profile.join("bruh.pid"))
        .unwrap()
        .parse()
        .unwrap();
    starting.abort();
    assert!(starting.await.unwrap_err().is_cancelled());
    for _ in 0..100 {
        if !alive(pid) && !profile.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!alive(pid));
    assert!(!profile.exists());
}

// ---------------------------------------------------------------- test helpers

/// Decode, so the file on disk can be compared with the bytes the model got.
fn base64_decode(s: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).unwrap()
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Whether a pid is a live process, as opposed to gone or a zombie waiting to
/// be reaped. `kill(pid, 0)` answers yes to a zombie, which is not "alive"
/// for the purpose of "did the browser die".
fn alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // `pid (comm) state ...` — comm can contain spaces and parens, so read the
    // state from after the last ')'.
    match stat.rsplit_once(')') {
        Some((_, rest)) => !rest.trim_start().starts_with('Z'),
        None => false,
    }
}

/// A password goes into the field in full and into the transcript not at all.
/// The result is a line the model reads, and a line the session file keeps.
#[tokio::test]
async fn a_password_is_verified_but_never_echoed() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.form_replace = true;
        b.replace_text = "hunter2-secret".into();
        b.secret_field = true;
    });
    let b = fake.browser();

    let done = ok(
        &b,
        json!({ "action": "form_input", "ref": "ref_1", "value": "hunter2-secret" }),
    )
    .await;
    assert!(!done.text.contains("hunter2"), "echoed: {}", done.text);
    assert!(
        done.text
            .contains("ref_1 is now a sensitive field (14 characters, not shown)"),
        "{}",
        done.text
    );

    // Nor when it did not land: the failure names lengths, not contents.
    fake.tweak(|b| {
        b.drop_text_input = true;
        b.text_value.clear();
    });
    let failed = err(
        &b,
        json!({ "action": "form_input", "ref": "ref_1", "value": "hunter2-secret" }),
    )
    .await;
    assert!(!failed.text.contains("hunter2"), "echoed: {}", failed.text);
    assert!(failed.text.contains("did not stick"), "{}", failed.text);
}

/// A click on a file input opens a native dialog, and the session sits behind
/// it until someone with a mouse comes along. Refused, with the way in.
#[tokio::test]
async fn a_click_on_a_file_input_is_refused_and_points_at_form_input() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.ref_is_file = true);
    let b = fake.browser();

    let refused = err(&b, json!({ "action": "click", "ref": "ref_0" })).await;

    assert!(refused.text.contains("file input"), "{}", refused.text);
    assert!(refused.text.contains("form_input"), "{}", refused.text);
    assert_eq!(
        fake.count_of("input.performActions"),
        0,
        "it clicked anyway"
    );
}

#[tokio::test]
async fn read_only_actions_do_not_activate_or_focus_a_page() {
    let fake = Fake::start().await;
    let b = fake.browser();
    for args in [
        json!({ "action": "screenshot" }),
        json!({ "action": "text" }),
        json!({ "action": "read_page" }),
        json!({ "action": "tabs" }),
        json!({ "action": "console" }),
        json!({ "action": "eval", "script": "42" }),
    ] {
        ok(&b, args).await;
    }
    assert_eq!(fake.count_of("browsingContext.activate"), 0);
    assert!(!fake.params_of("script.evaluate").iter().any(|params| {
        params["expression"]
            .as_str()
            .is_some_and(|s| s.contains("window.focus()"))
    }));
}

#[tokio::test]
async fn failed_tab_activation_never_sends_input_to_another_tab() {
    let fake = Fake::start().await;
    let b = fake.browser();
    fake.tweak(|b| b.error_on = Some("browsingContext.activate".into()));
    let refused = err(&b, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert!(
        refused.text.contains("browsingContext.activate refused"),
        "{}",
        refused.text
    );
    assert_eq!(fake.count_of("input.performActions"), 0);
}

#[tokio::test]
async fn google_signin_rejection_is_diagnostic_not_a_retry_or_session_failure() {
    let fake = Fake::start().await;
    fake.tweak(|b| {
        b.page_text =
            "Couldn't sign you in\nThis browser or app may not be secure. Learn more".into();
    });
    let browser = fake.browser();
    let rejected = "https://accounts.google.com/v3/signin/rejected?service=mail";
    let out = ok(
        &browser,
        json!({"action":"navigate", "url":rejected, "screenshot":false}),
    )
    .await;
    assert!(
        out.text.contains("sign-in blocked by Google:"),
        "{}",
        out.text
    );
    assert!(out.text.contains("exact cause is not exposed"));
    assert!(out.text.contains("ordinary Firefox"));
    assert!(out.text.contains("select its profile once"));
    assert!(out.text.contains(":browser-profile"));
    assert!(out.text.contains("across sites on every launch"));
    assert!(out.text.contains("elements:"), "page refs remain usable");
    assert_eq!(fake.count_of("browsingContext.navigate"), 1);
    assert_eq!(fake.count_of("input.performActions"), 0);
    assert_eq!(fake.connections.load(Ordering::SeqCst), 1);

    // Reads after a manual sign-in attempt also explain the refusal.
    let read = ok(&browser, json!({"action":"read_page"})).await;
    assert!(read.text.contains("sign-in blocked by Google:"));
    let text = ok(&browser, json!({"action":"text"})).await;
    assert!(text.text.contains("sign-in blocked by Google:"));

    // Other rejection reasons and pages must not be diagnosed as this one.
    fake.tweak(|b| b.page_text = "Wrong password. Try again.".into());
    let password = ok(&browser, json!({"action":"read_page"})).await;
    assert!(!password.text.contains("sign-in blocked by Google:"));
    fake.tweak(|b| b.page_text = "This browser or app may not be secure.".into());
    let elsewhere = ok(
        &browser,
        json!({"action":"navigate", "url":"https://example.test/", "screenshot":false}),
    )
    .await;
    assert!(!elsewhere.text.contains("sign-in blocked by Google:"));
    assert_eq!(fake.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn text_edit_preserves_leading_trailing_whitespace_and_trailing_newlines() {
    let fake = Fake::start().await;
    fake.tweak(|b| b.form_replace = true);
    let b = fake.browser();

    for value in [" foo ", "para1\npara2\n"] {
        fake.tweak(|b| b.replace_text = value.to_string());
        let done = ok(
            &b,
            json!({ "action": "form_input", "ref": "ref_1", "value": value, "screenshot": false }),
        )
        .await;
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(fake.behaviour.lock().unwrap().text_value, value);
    }

    // Appending text with a trailing space must verify against the untrimmed value.
    fake.tweak(|b| b.text_value = "start".into());
    let done = ok(
        &b,
        json!({ "action": "type", "ref": "ref_1", "text": "hello ", "screenshot": false }),
    )
    .await;
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(fake.behaviour.lock().unwrap().text_value, "starthello ");

    // A contenteditable control normalizes NBSP/CRLF and trims on readback, so
    // Rust-side verification must apply the same normalization when checking
    // both replacements and appends.
    fake.tweak(|b| b.content_editable_field = true);
    let ce_value = " \u{00a0}hello\u{00a0}world\n";
    fake.tweak(|b| b.replace_text = ce_value.to_string());
    let done = ok(
        &b,
        json!({ "action": "form_input", "ref": "ref_1", "value": ce_value, "screenshot": false }),
    )
    .await;
    assert!(!done.is_error, "{}", done.text);

    fake.tweak(|b| b.text_value = "start".into());
    let done = ok(
        &b,
        json!({ "action": "type", "ref": "ref_1", "text": " \u{00a0}more ", "screenshot": false }),
    )
    .await;
    assert!(!done.is_error, "{}", done.text);
}
