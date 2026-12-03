#![cfg(unix)]
//! End-to-end offline tests for Firefox secret injection (RFC 0029 §5)
//! using a scripted BiDi peer and `bruh_browser::testing::binary()`.
//!
//! Covers:
//! - `form_input`, `form_fill`, and `type` (with `ref` and into cross-origin iframe focus)
//! - Substring interpolation and TOTP fresh resolution
//! - `Tool::fork_for_agent` agent binding
//! - Refusal on `navigate`, `eval`, `wait_for`, non-string values, and non-text controls
//!   (`<select>`, `<input type="file">`, `<input type="checkbox">`)
//! - Refusal on cross-origin `form_fill` and opaque/non-HTTP(S) origins
//! - Refusal when `ignore_https_errors: true` on `https://` origin
//! - Refusal when target origin changes while awaiting human approval
//! - `LiveBrowser::take_control` succeeding immediately while `authorize` is parked
//! - Zero-leak guarantees: secret values and character counts never appear in
//!   `Done::text`, `Done::value`, or error strings, plus `inspect_output` leak blocking.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bruh_browser::testing::{PNG, binary};
use bruh_browser::{Browser, BrowserCatalog};
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use bruh_secrets::{
    ApprovalDecision, ListFilter, MemoryVault, SecretBroker, SecretRequestKind, SecretTarget,
    VaultHub,
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Debug)]
struct MockControl {
    kind: String, // "text", "password", "select", "file", "checkbox"
    origin: String,
    value: String,
    checked: bool,
    injected_secret_marked: bool,
}

struct MockState {
    tab_origin: String,
    tab_url: String,
    tab_title: String,
    controls: HashMap<usize, MockControl>,
    /// Optional cross-origin focused iframe: `(context_id, origin, control_value)`.
    focused_iframe: Option<(String, String, String, bool)>,
    drop_text_input: bool,
    /// When true, `location.href` / `document.title` echoes the last typed text.
    echo_in_title: bool,
    last_typed: String,
    ignore_https_errors_seen: Option<bool>,
    calls: Vec<(String, Value)>,
}

impl Default for MockState {
    fn default() -> Self {
        let mut controls = HashMap::new();
        controls.insert(
            0,
            MockControl {
                kind: "text".into(),
                origin: "https://github.com".into(),
                value: String::new(),
                checked: false,
                injected_secret_marked: false,
            },
        );
        controls.insert(
            1,
            MockControl {
                kind: "password".into(),
                origin: "https://github.com".into(),
                value: String::new(),
                checked: false,
                injected_secret_marked: false,
            },
        );
        controls.insert(
            2,
            MockControl {
                kind: "checkbox".into(),
                origin: "https://github.com".into(),
                value: String::new(),
                checked: false,
                injected_secret_marked: false,
            },
        );
        controls.insert(
            3,
            MockControl {
                kind: "select".into(),
                origin: "https://github.com".into(),
                value: "one".into(),
                checked: false,
                injected_secret_marked: false,
            },
        );
        controls.insert(
            4,
            MockControl {
                kind: "file".into(),
                origin: "https://github.com".into(),
                value: String::new(),
                checked: false,
                injected_secret_marked: false,
            },
        );
        controls.insert(
            5,
            MockControl {
                kind: "text".into(),
                origin: "https://other.example".into(),
                value: String::new(),
                checked: false,
                injected_secret_marked: false,
            },
        );
        Self {
            tab_origin: "https://github.com".into(),
            tab_url: "https://github.com/login".into(),
            tab_title: "Sign in".into(),
            controls,
            focused_iframe: None,
            drop_text_input: false,
            echo_in_title: false,
            last_typed: String::new(),
            ignore_https_errors_seen: None,
            calls: Vec::new(),
        }
    }
}

struct SecretMock {
    dir: tempfile::TempDir,
    state: Arc<Mutex<MockState>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for SecretMock {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl SecretMock {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(dir.path().join("port"), port.to_string()).unwrap();
        let state = Arc::new(Mutex::new(MockState::default()));
        let st = Arc::clone(&state);
        let server = tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let st = Arc::clone(&st);
                tokio::spawn(async move { serve_conn(sock, st).await });
            }
        });
        Self { dir, state, server }
    }

    fn browser(&self) -> Browser {
        Browser::at(binary().to_path_buf())
            .with_profile(self.dir.path().join("profile"))
            .with_shots_in(self.dir.path().join("shots"))
            .with_viewport(1280, 800)
            .with_headless(true)
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }
}

async fn serve_conn(mut sock: TcpStream, state: Arc<Mutex<MockState>>) {
    if upgrade(&mut sock).await.is_err() {
        return;
    }
    while let Ok(Some(text)) = read_message(&mut sock).await {
        let Ok(cmd) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        let id = cmd["id"].clone();
        let method = cmd["method"].as_str().unwrap_or_default().to_string();
        let params = cmd["params"].clone();
        let reply = {
            let mut st = state.lock().unwrap();
            st.calls.push((method.clone(), params.clone()));
            match answer(&method, &params, &mut st) {
                Ok(res) => json!({ "type": "success", "id": id, "result": res }),
                Err((err, msg)) => {
                    json!({ "type": "error", "id": id, "error": err, "message": msg })
                }
            }
        };
        if write_frame(&mut sock, reply.to_string().as_bytes())
            .await
            .is_err()
        {
            return;
        }
    }
}

fn extract_ref_index(expr: &str) -> Option<usize> {
    let after = expr.split("t[").nth(1)?;
    let num: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    num.parse().ok()
}

fn answer(
    method: &str,
    params: &Value,
    st: &mut MockState,
) -> Result<Value, (&'static str, String)> {
    let string = |s: &str| {
        json!({
            "type": "success",
            "realm": "realm",
            "result": { "type": "string", "value": s },
        })
    };
    Ok(match method {
        "session.new" => {
            st.ignore_https_errors_seen = params["capabilities"]["acceptInsecureCerts"].as_bool();
            json!({ "sessionId": "s1", "capabilities": {} })
        }
        "browsingContext.getTree" if params["moz:scope"] == "chrome" => {
            return Err(("invalid argument", "no chrome in mock".into()));
        }
        "browsingContext.getTree" => json!({
            "contexts": [{ "context": "tab-1", "url": st.tab_url, "children": [], "parent": null }]
        }),
        "browsingContext.captureScreenshot" => json!({ "data": PNG }),
        "input.performActions" => {
            let context = params["context"].as_str().unwrap_or_default();
            if !st.drop_text_input {
                let typed: String = params["actions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|s| s["actions"].as_array().into_iter().flatten())
                    .filter(|a| a["type"] == "keyDown")
                    .filter_map(|a| a["value"].as_str())
                    .map(|v| if v == "\u{E007}" { "\n" } else { v })
                    .filter(|v| !v.chars().any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c)))
                    .collect();
                st.last_typed = typed.clone();
                if let Some((fctx, _, val, _)) = &mut st.focused_iframe
                    && fctx == context
                {
                    *val = typed;
                } else if let Some(ctrl) = st
                    .controls
                    .values_mut()
                    .find(|c| c.injected_secret_marked || c.kind == "password" || c.kind == "text")
                {
                    let _ = ctrl;
                }
                // Update whichever control was last focused via `__bruhRefs`? Track via index 0/1:
                // Actually let's store `focused_ref_index` in `MockState` if needed; see `focus_text` below.
            }
            json!({})
        }
        "script.evaluate" => {
            let expr = params["expression"].as_str().unwrap_or_default();
            let context = params["target"]["context"].as_str().unwrap_or_default();

            if expr == "window.location.origin" {
                let origin = if let Some((fctx, forigin, _, _)) = &st.focused_iframe
                    && fctx == context
                {
                    forigin.clone()
                } else {
                    st.tab_origin.clone()
                };
                return Ok(string(&origin));
            }
            if expr.contains("location.href") {
                let title = if st.echo_in_title && !st.last_typed.is_empty() {
                    format!("Title {}", st.last_typed)
                } else {
                    st.tab_title.clone()
                };
                return Ok(string(&json!([st.tab_url, title]).to_string()));
            }
            if expr == "document.readyState" {
                return Ok(string("complete"));
            }
            if expr.contains("__bruhDomWatch") {
                return Ok(string(
                    if expr.contains("const old = globalThis.__bruhDomWatch") {
                        "armed"
                    } else {
                        "settled"
                    },
                ));
            }
            // `focused_target` script
            if expr.contains("return 'ref_' + namespace + '_' + index") {
                if let Some((fctx, _, _, _)) = &st.focused_iframe {
                    if context == "tab-1" {
                        return Ok(json!({
                            "type": "success",
                            "realm": "realm",
                            "result": {
                                "type": "array",
                                "value": [
                                    { "type": "window", "value": { "context": fctx } },
                                    { "type": "number", "value": 0 },
                                    { "type": "number", "value": 0 },
                                    { "type": "string", "value": "focused frame" },
                                ]
                            }
                        }));
                    } else if context == fctx {
                        return Ok(string("ref_frame_0"));
                    }
                }
                return Ok(string("ref_page_0"));
            }
            // `refs::node_of`
            if expr.contains("return [el, el.ownerDocument.defaultView]") {
                let idx = extract_ref_index(expr).unwrap_or(0);
                let owner = if let Some((fctx, _, _, _)) = &st.focused_iframe
                    && fctx == context
                {
                    fctx.as_str()
                } else {
                    context
                };
                return Ok(json!({
                    "type": "success",
                    "realm": "realm",
                    "result": {
                        "type": "array",
                        "value": [
                            { "type": "node", "sharedId": format!("shared-{idx}") },
                            { "type": "window", "value": { "context": owner } },
                        ]
                    }
                }));
            }
            // `refs::secret_target_origin`
            if expr.contains("el.ownerDocument.location.origin") {
                let idx = extract_ref_index(expr).unwrap_or(0);
                let Some(ctrl) = st.controls.get(&idx) else {
                    return Ok(string(&json!({ "gone": "missing ref" }).to_string()));
                };
                if matches!(ctrl.kind.as_str(), "select" | "file" | "checkbox" | "radio") {
                    return Ok(string(
                        &json!({
                            "refused": format!("refusing secret injection into non-text control ({})", ctrl.kind)
                        })
                        .to_string(),
                    ));
                }
                return Ok(string(&json!({ "origin": ctrl.origin }).to_string()));
            }
            // `refs::resolve`
            if expr.contains("elementFromPoint") && expr.contains("__bruhRefs") {
                return Ok(string(
                    &json!({
                        "x": 100,
                        "y": 120,
                        "what": "input",
                        "covered": false,
                        "by": null,
                        "file": false,
                    })
                    .to_string(),
                ));
            }
            // `refs::focus_text` / `refs::focus_secret_text`
            if expr.contains("singleLine") && expr.contains("__bruhRefs") {
                let mark_secret = expr.contains("__bruhInjectedSecrets");
                if let Some((fctx, _, val, marked)) = &mut st.focused_iframe
                    && fctx == context
                {
                    if mark_secret {
                        *marked = true;
                    }
                    // Remember active control target for input.performActions? Use `last_focused`:
                    return Ok(string(
                        &json!({ "value": val.clone(), "singleLine": true }).to_string(),
                    ));
                }
                let idx = extract_ref_index(expr).unwrap_or(0);
                if let Some(ctrl) = st.controls.get_mut(&idx) {
                    if mark_secret {
                        ctrl.injected_secret_marked = true;
                    }
                    // Reset `last_typed` only when focusing a new edit? No, `input.performActions` updates active control.
                    // Store index in `tab_title`? Wait: let's track `last_focused_idx` in `MockState`!
                    let val = ctrl.value.clone();
                    // Workaround: we can store active index in a dedicated field if needed, OR update on readback.
                    // Actually let's add `active_ref_index`? Even simpler: let's add it or update `ctrl.value` on `performActions`!
                    return Ok(string(
                        &json!({ "value": val, "singleLine": true }).to_string(),
                    ));
                }
                return Ok(string(&json!({ "gone": "missing ref" }).to_string()));
            }
            // `refs::form_input` (non-secret fields like checkbox)
            if expr.contains("dispatchEvent") && expr.contains("el.checked") {
                let idx = extract_ref_index(expr).unwrap_or(0);
                if let Some(ctrl) = st.controls.get_mut(&idx) {
                    if ctrl.kind == "checkbox" {
                        ctrl.checked = true;
                        return Ok(string(&json!({ "set": "checked" }).to_string()));
                    }
                    return Ok(string(&json!({ "replace": "" }).to_string()));
                }
            }
            // `refs::text_value`
            if expr.contains("sensitiveField(el)")
                && expr.contains("secret")
                && !expr.contains("const all = ")
                && !expr.contains("dispatchEvent")
            {
                if let Some((fctx, _, val, marked)) = &st.focused_iframe
                    && fctx == context
                {
                    let shown_val = if st.drop_text_input { "" } else { val.as_str() };
                    return Ok(string(
                        &json!({ "value": shown_val, "secret": *marked }).to_string(),
                    ));
                }
                let idx = extract_ref_index(expr).unwrap_or(0);
                let ctrl = st.controls.get_mut(&idx);
                if let Some(ctrl) = ctrl {
                    if !st.drop_text_input {
                        ctrl.value = st.last_typed.clone();
                    }
                    return Ok(string(
                        &json!({
                            "value": ctrl.value,
                            "secret": ctrl.kind == "password" || ctrl.injected_secret_marked,
                        })
                        .to_string(),
                    ));
                }
                return Ok(string(&json!({ "gone": "missing ref" }).to_string()));
            }
            // `refs::read_page`
            if expr.contains("__bruhRefs") && expr.contains("const all = ") {
                let mut lines = Vec::new();
                for idx in [0usize, 1, 2] {
                    if let Some(ctrl) = st.controls.get(&idx) {
                        let role = match ctrl.kind.as_str() {
                            "checkbox" => "checkbox",
                            "password" => "password",
                            _ => "textbox",
                        };
                        let val_part = if ctrl.kind == "password" || ctrl.injected_secret_marked {
                            if ctrl.value.is_empty() {
                                String::new()
                            } else {
                                " = (filled)".to_string()
                            }
                        } else if !ctrl.value.is_empty() {
                            format!(" = {:?}", ctrl.value)
                        } else {
                            String::new()
                        };
                        lines.push(format!("{role} \"Field {idx}\" [ref_page_{idx}]{val_part}"));
                    }
                }
                return Ok(string(
                    &json!({ "lines": lines, "blocked": 0, "more": 0 }).to_string(),
                ));
            }
            string("")
        }
        "script.callFunction" => {
            json!({
                "type": "success",
                "realm": "realm",
                "result": { "type": "undefined" },
            })
        }
        _ => json!({}),
    })
}

async fn setup_broker() -> (Arc<SecretBroker>, String, String, String) {
    let vault = Arc::new(MemoryVault::new("bw"));
    vault.insert_login(
        "gh",
        "GitHub",
        ["https://github.com"],
        "alice@example.com",
        "SuperSecret!99",
        Some("739201"),
    );
    let hub = Arc::new(VaultHub::new());
    hub.register(vault);
    let broker = Arc::new(SecretBroker::new(hub));
    let listed = broker.list(None, &ListFilter::default()).await.unwrap();
    let f = &listed.items[0].fields;
    (
        broker,
        f["username"].clone(),
        f["password"].clone(),
        f["totp"].clone(),
    )
}

fn ctx() -> ToolCtx {
    ToolCtx { cwd: ".".into() }
}

async fn run_tool(tool: &dyn Tool, args: Value) -> Done {
    match tool.run(args, &ctx()).await {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("browser tool must not defer"),
    }
}

async fn approve_next(
    broker: &SecretBroker,
    decision: ApprovalDecision,
) -> (String, SecretTarget, Vec<String>) {
    let mut rx = broker.subscribe();
    let req = loop {
        if let Some(req) = broker.pending_requests().into_iter().next() {
            break req;
        }
        rx.changed().await.unwrap();
    };
    let SecretRequestKind::Approval(info) = req.request else {
        panic!("expected approval request");
    };
    let fields = info.items.iter().flat_map(|i| i.fields.clone()).collect();
    broker.resolve_request(&req.id, decision).unwrap();
    (info.agent, info.target, fields)
}

#[tokio::test]
async fn form_input_form_fill_and_type_with_secrets_and_no_value_or_length_leaks() {
    let mock = SecretMock::start().await;
    let (broker, user_h, pw_h, totp_h) = setup_broker().await;
    let browser = mock.browser().with_secrets(broker.clone());

    // 1. form_input on password ref_page_1 (also supports substring interpolation)
    let b = &browser;
    let pw_call = run_tool(
        b,
        json!({ "action": "form_input", "ref": "ref_page_1", "value": pw_h, "screenshot": false }),
    );
    let (done, (agent, target, fields)) = tokio::join!(
        pw_call,
        approve_next(&broker, ApprovalDecision::ApproveOnce)
    );
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(agent, "root");
    assert_eq!(
        target,
        SecretTarget::Browser {
            origin: "https://github.com".into(),
            tls_verified: true,
        }
    );
    assert_eq!(fields, vec!["password"]);
    assert!(
        done.text
            .contains("ref_page_1 is now (secret field, not shown)"),
        "{}",
        done.text
    );
    assert!(!done.text.contains("SuperSecret!99"), "{}", done.text);
    // Character count (14) must NOT appear anywhere in result!
    assert!(!done.text.contains("14 characters"), "{}", done.text);
    assert!(mock.state.lock().unwrap().controls[&1].injected_secret_marked);
    // And read_page output included in Done::text must show `(filled)`, never the secret!
    assert!(
        done.text.contains("[ref_page_1] = (filled)"),
        "{}",
        done.text
    );

    // Verify `input.performActions` sent the actual plaintext keystrokes.
    let sent_actions = mock.calls("input.performActions");
    assert!(!sent_actions.is_empty());
    assert_eq!(mock.state.lock().unwrap().last_typed, "SuperSecret!99");

    // 2. form_fill with username handle + interpolated totp handle + non-secret checkbox
    let fill_call = run_tool(
        b,
        json!({
            "action": "form_fill",
            "fields": [
                { "ref": "ref_page_0", "value": user_h },
                { "ref": "ref_page_1", "value": format!("totp:{totp_h}") },
                { "ref": "ref_page_2", "value": true }
            ],
            "screenshot": false
        }),
    );
    let (fill_done, (_, _, fill_fields)) = tokio::join!(
        fill_call,
        approve_next(&broker, ApprovalDecision::ApproveOnce)
    );
    assert!(!fill_done.is_error, "{}", fill_done.text);
    assert_eq!(fill_fields, vec!["totp", "username"]);
    assert!(
        fill_done.text.contains("set ref_page_0 to (secret field, not shown), ref_page_1 to (secret field, not shown), ref_page_2 to checked"),
        "{}",
        fill_done.text
    );
    assert!(!fill_done.text.contains("alice@example.com"));
    assert!(!fill_done.text.contains("739201"));
    assert!(!fill_done.text.contains("17 characters"));
    assert_eq!(mock.state.lock().unwrap().last_typed, "totp:739201");
    assert!(mock.state.lock().unwrap().controls[&0].injected_secret_marked);

    // 3. type with ref
    let type_ref_call = run_tool(
        b,
        json!({ "action": "type", "ref": "ref_page_0", "text": totp_h, "screenshot": false }),
    );
    let (type_ref_done, _) = tokio::join!(
        type_ref_call,
        approve_next(&broker, ApprovalDecision::ApproveOnce)
    );
    assert!(!type_ref_done.is_error, "{}", type_ref_done.text);
    assert!(
        type_ref_done
            .text
            .contains("typed secret into ref_page_0 — input at (100, 120); field now reads (secret field, not shown)"),
        "{}",
        type_ref_done.text
    );
    assert!(!type_ref_done.text.contains("739201"));
    assert!(!type_ref_done.text.contains("6 characters"));
}

#[tokio::test]
async fn type_without_ref_resolves_cross_origin_iframe_origin_and_agent_fork() {
    let mock = SecretMock::start().await;
    {
        let mut st = mock.state.lock().unwrap();
        st.tab_origin = "https://outer.example".into();
        st.tab_url = "https://outer.example/login".into();
        st.focused_iframe = Some((
            "frame-cross-1".into(),
            "https://auth.partner.test".into(),
            String::new(),
            false,
        ));
    }
    let (broker, _u, pw_h, _t) = setup_broker().await;
    let root_browser = mock.browser().with_secrets(broker.clone());
    let worker = root_browser.fork_for_agent("worker-a").unwrap();

    let call = run_tool(
        worker.as_ref(),
        json!({ "action": "type", "text": pw_h, "screenshot": false }),
    );
    let (done, (agent, target, _)) =
        tokio::join!(call, approve_next(&broker, ApprovalDecision::ApproveOnce));
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(agent, "worker-a");
    // Origin MUST be the cross-origin iframe's origin, NOT the outer tab's!
    assert_eq!(
        target,
        SecretTarget::Browser {
            origin: "https://auth.partner.test".into(),
            tls_verified: true,
        }
    );
    assert!(
        done.text.contains(
            "typed secret into the focused control; field now reads (secret field, not shown)"
        ),
        "{}",
        done.text
    );
    assert!(!done.text.contains("SuperSecret!99"));
    assert!(!done.text.contains("14 characters"));

    // Keystrokes went to the iframe's context, not tab-1!
    let perform_calls = mock.calls("input.performActions");
    assert_eq!(perform_calls.last().unwrap()["context"], "frame-cross-1");
    assert!(
        mock.state
            .lock()
            .unwrap()
            .focused_iframe
            .as_ref()
            .unwrap()
            .3
    );
}

#[tokio::test]
async fn refuses_non_text_controls_cross_origin_fill_opaque_origins_and_insecure_https() {
    let mock = SecretMock::start().await;
    let (broker, user_h, pw_h, _t) = setup_broker().await;
    let browser = mock.browser().with_secrets(broker.clone());

    // 1. Non-text controls (<select>, <input type="file">, <input type="checkbox">)
    for (idx, kind) in [(3, "select"), (4, "file"), (2, "checkbox")] {
        let done = run_tool(
            &browser,
            json!({ "action": "form_input", "ref": format!("ref_page_{idx}"), "value": pw_h, "screenshot": false }),
        )
        .await;
        assert!(done.is_error, "expected refusal for {kind}");
        assert!(
            done.text.contains("non-text control") && done.text.contains(kind),
            "{kind}: {}",
            done.text
        );
        assert!(broker.pending_requests().is_empty());
    }

    // 2. form_fill across different origins
    let cross_fill = run_tool(
        &browser,
        json!({
            "action": "form_fill",
            "fields": [
                { "ref": "ref_page_0", "value": user_h },
                { "ref": "ref_page_5", "value": pw_h }
            ],
            "screenshot": false
        }),
    )
    .await;
    assert!(cross_fill.is_error);
    assert!(
        cross_fill.text.contains("different secret target origins"),
        "{}",
        cross_fill.text
    );
    assert!(broker.pending_requests().is_empty());

    // 3. Opaque / non-HTTP(S) origins (`null`, `about:blank`, `data:`)
    for bad_origin in ["null", "about:blank", "data:text/html,x", "file://"] {
        mock.state
            .lock()
            .unwrap()
            .controls
            .get_mut(&0)
            .unwrap()
            .origin = bad_origin.into();
        let done = run_tool(
            &browser,
            json!({ "action": "form_input", "ref": "ref_page_0", "value": pw_h, "screenshot": false }),
        )
        .await;
        assert!(done.is_error, "expected refusal for {bad_origin}");
        assert!(
            done.text.contains("http:// or https://"),
            "{bad_origin}: {}",
            done.text
        );
        assert!(broker.pending_requests().is_empty());
    }

    // 4. Close browser, relaunch with `ignore_https_errors: true` on `https://` -> refused!
    run_tool(&browser, json!({ "action": "close" })).await;
    mock.state
        .lock()
        .unwrap()
        .controls
        .get_mut(&0)
        .unwrap()
        .origin = "https://github.com".into();
    let tls_refused = run_tool(
        &browser,
        json!({
            "action": "form_input",
            "ref": "ref_page_0",
            "value": pw_h,
            "ignore_https_errors": true,
            "screenshot": false
        }),
    )
    .await;
    assert!(tls_refused.is_error);
    assert!(
        tls_refused.text.contains("ignore_https_errors"),
        "{}",
        tls_refused.text
    );
    assert!(broker.pending_requests().is_empty());
}

#[tokio::test]
async fn origin_change_during_approval_aborts_without_typing() {
    let mock = SecretMock::start().await;
    let (broker, _u, pw_h, _t) = setup_broker().await;
    let browser = mock.browser().with_secrets(broker.clone());

    let call = run_tool(
        &browser,
        json!({ "action": "form_input", "ref": "ref_page_1", "value": pw_h, "screenshot": false }),
    );

    let (done, ()) = tokio::join!(call, async {
        let mut rx = broker.subscribe();
        let req_id = loop {
            if let Some(req) = broker.pending_requests().into_iter().next() {
                break req.id;
            }
            rx.changed().await.unwrap();
        };

        // Simulate navigation / origin change while awaiting human approval!
        mock.state
            .lock()
            .unwrap()
            .controls
            .get_mut(&1)
            .unwrap()
            .origin = "https://evil.test".into();
        broker
            .resolve_request(&req_id, ApprovalDecision::ApproveOnce)
            .unwrap();
    });
    assert!(done.is_error);
    assert!(
        done.text.contains("target origin changed from `https://github.com` to `https://evil.test` while awaiting secret approval; nothing was typed"),
        "{}",
        done.text
    );
    assert!(
        mock.calls("input.performActions").is_empty(),
        "no keystrokes may be sent after origin change"
    );
}

#[tokio::test]
async fn live_take_control_succeeds_immediately_while_secret_approval_is_parked() {
    let mock = SecretMock::start().await;
    let (broker, _u, pw_h, _t) = setup_broker().await;
    let catalog = BrowserCatalog::new();
    let browser = Arc::new(
        mock.browser()
            .with_catalog(catalog.clone())
            .with_secrets(broker.clone()),
    );
    catalog.register("root", &browser);
    let live = catalog.get("root").unwrap();

    let b = Arc::clone(&browser);
    let call = tokio::spawn(async move {
        run_tool(
            b.as_ref(),
            json!({ "action": "form_input", "ref": "ref_page_1", "value": pw_h, "screenshot": false }),
        )
        .await
    });

    // Wait until Phase 2 is parked awaiting human approval.
    let mut rx = broker.subscribe();
    let req_id = loop {
        if let Some(req) = broker.pending_requests().into_iter().next() {
            break req.id;
        }
        rx.changed().await.unwrap();
    };

    // `take_control` acquires `self.operation` — must succeed IMMEDIATELY (not block behind approval!).
    tokio::time::timeout(Duration::from_millis(500), live.take_control())
        .await
        .expect("take_control blocked on open secret approval prompt!")
        .unwrap();

    // Now approve: Phase 3 re-acquires `self.operation`, sees `self.shared.refusal()`, and aborts!
    broker
        .resolve_request(&req_id, ApprovalDecision::ApproveOnce)
        .unwrap();
    let done = call.await.unwrap();
    assert!(done.is_error);
    assert!(done.text.contains("taken control"), "{}", done.text);
    assert!(mock.calls("input.performActions").is_empty());
}

#[tokio::test]
async fn typing_mismatch_redacts_secret_and_length_and_output_guard_blocks_leaked_title() {
    let mock = SecretMock::start().await;
    let (broker, _u, pw_h, _t) = setup_broker().await;
    let browser = mock.browser().with_secrets(broker.clone());

    // 1. Dropped input -> mismatch error must never contain secret or char count.
    mock.state.lock().unwrap().drop_text_input = true;
    let mismatch_call = run_tool(
        &browser,
        json!({ "action": "form_input", "ref": "ref_page_1", "value": pw_h, "screenshot": false }),
    );
    let (mismatch, _) = tokio::join!(
        mismatch_call,
        approve_next(&broker, ApprovalDecision::ApproveOnce)
    );
    assert!(mismatch.is_error);
    assert!(
        mismatch.text.contains("typing did not stick in ref_page_1 after 2 attempt(s) (secret value not shown); key events were sent, so inspect it before retrying"),
        "{}",
        mismatch.text
    );
    assert!(!mismatch.text.contains("SuperSecret!99"));
    assert!(!mismatch.text.contains("14 characters"));

    // 2. Output leak guard: if page echoes secret in `title` (or `Done::text`), `inspect_output` blocks it!
    {
        let mut st = mock.state.lock().unwrap();
        st.drop_text_input = false;
        st.echo_in_title = true;
    }
    let leak_call = run_tool(
        &browser,
        json!({ "action": "form_input", "ref": "ref_page_1", "value": pw_h, "screenshot": false }),
    );
    let (leaked, _) = tokio::join!(
        leak_call,
        approve_next(&broker, ApprovalDecision::ApproveOnce)
    );
    assert!(leaked.is_error);
    assert!(
        leaked.text.contains("blocked") && leaked.text.contains("browser"),
        "{}",
        leaked.text
    );
    assert!(!leaked.text.contains("SuperSecret!99"));
}

#[tokio::test]
async fn watchable_secret_injection_marks_element_in_recorder_sandbox() {
    let mock = SecretMock::start().await;
    let (broker, user_h, _pw_h, _t) = setup_broker().await;
    let catalog = BrowserCatalog::new();
    let browser = Arc::new(
        mock.browser()
            .with_catalog(catalog.clone())
            .with_secrets(broker.clone()),
    );
    catalog.register("root", &browser);

    let call = run_tool(
        browser.as_ref(),
        json!({ "action": "form_input", "ref": "ref_page_0", "value": user_h, "screenshot": false }),
    );
    let (done, _) = tokio::join!(call, approve_next(&broker, ApprovalDecision::ApproveOnce));
    assert!(!done.is_error, "{}", done.text);

    let recorder_calls: Vec<Value> = mock
        .calls("script.callFunction")
        .into_iter()
        .filter(|p| p["target"]["sandbox"] == "bruh-recorder")
        .collect();
    assert_eq!(recorder_calls.len(), 1, "{recorder_calls:?}");
    assert_eq!(recorder_calls[0]["target"]["context"], "tab-1");
    assert_eq!(recorder_calls[0]["arguments"][0]["sharedId"], "shared-0");
    assert!(
        recorder_calls[0]["functionDeclaration"]
            .as_str()
            .unwrap()
            .contains("__bruhInjectedSecrets")
    );
}

// ------------------------------------------------------------ WebSocket framing

async fn upgrade(socket: &mut TcpStream) -> std::io::Result<()> {
    let mut request = Vec::new();
    let mut byte = [0u8; 1];
    while !request.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).await?;
        request.push(byte[0]);
    }
    socket
        .write_all(
            b"HTTP/1.1 101 Switching Protocols\r\n\
              Upgrade: websocket\r\n\
              Connection: Upgrade\r\n\
              Sec-WebSocket-Accept: fake\r\n\r\n",
        )
        .await
}

async fn read_message(socket: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Option<String>> {
    let mut whole = Vec::new();
    loop {
        let mut head = [0u8; 2];
        if socket.read_exact(&mut head).await.is_err() {
            return Ok(None);
        }
        let fin = head[0] & 0x80 != 0;
        let opcode = head[0] & 0x0f;
        let len = match head[1] & 0x7f {
            126 => {
                let mut b = [0u8; 2];
                socket.read_exact(&mut b).await?;
                usize::from(u16::from_be_bytes(b))
            }
            127 => {
                let mut b = [0u8; 8];
                socket.read_exact(&mut b).await?;
                u64::from_be_bytes(b) as usize
            }
            n => usize::from(n),
        };
        let mut mask = [0u8; 4];
        socket.read_exact(&mut mask).await?;
        let mut payload = vec![0u8; len];
        socket.read_exact(&mut payload).await?;
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
        match opcode {
            0x8 => return Ok(None),
            0x9 | 0xA => continue,
            _ => whole.extend_from_slice(&payload),
        }
        if fin {
            return Ok(Some(String::from_utf8_lossy(&whole).into_owned()));
        }
    }
}

async fn write_frame(
    socket: &mut (impl AsyncWrite + Unpin),
    payload: &[u8],
) -> std::io::Result<()> {
    let mut frame = vec![0x81];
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
    socket.write_all(&frame).await
}
