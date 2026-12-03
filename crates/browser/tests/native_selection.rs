//! Native keyboard and selection regressions in disposable, local-only Firefox.
//!
//! Run with `cargo test -p bruh-browser --test native_selection -- --ignored --nocapture`.
//! Set `BRUH_TEST_HEADFUL=1` to exercise the same fixtures in a visible Firefox.
//! These tests never load a real website or use an existing browser profile.

use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const REPORT: &str = r#"<script>
(() => {
  const controls = [...document.querySelectorAll('[data-probe]')];
  const keys = Object.fromEntries(controls.map(el => [el.id, []]));
  const report = el => {
    let start = null, end = null;
    if (el.isContentEditable) {
      const selection = getSelection();
      if (selection.rangeCount && el.contains(selection.anchorNode) && el.contains(selection.focusNode)) {
        const offset = (node, at) => {
          const range = document.createRange();
          range.selectNodeContents(el);
          range.setEnd(node, at);
          return range.toString().length;
        };
        start = offset(selection.anchorNode, selection.anchorOffset);
        end = offset(selection.focusNode, selection.focusOffset);
      }
    } else {
      start = el.selectionStart;
      end = el.selectionEnd;
    }
    top.postMessage({ fixture: 'native-selection', state: {
      id: el.id,
      value: el.isContentEditable ? el.textContent : el.value,
      focused: document.activeElement === el,
      start, end, keys: keys[el.id], origin: location.origin
    } }, '__TOP_ORIGIN__');
  };
  for (const el of controls) {
    el.addEventListener('keydown', event => {
      keys[el.id].push({ key: event.key, trusted: event.isTrusted });
    });
    for (const name of ['focus', 'blur', 'input', 'keyup', 'mouseup', 'dblclick', 'select'])
      el.addEventListener(name, () => queueMicrotask(() => report(el)));
    report(el);
  }
  document.addEventListener('selectionchange', () => controls.forEach(report));
})();
</script>"#;

async fn attempt(browser: &Browser, args: Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::path::PathBuf::from("."),
    };
    match browser.run(args, &ctx).await {
        ToolOut::Done(done) => done,
        _ => panic!("unexpected pending browser result"),
    }
}

async fn call(browser: &Browser, args: Value) -> Done {
    let done = attempt(browser, args.clone()).await;
    assert!(!done.is_error, "{args} failed: {}", done.text);
    done
}

async fn probe(browser: &Browser, script: &str) -> Value {
    let done = call(browser, json!({ "action": "eval", "script": script })).await;
    let text = done
        .text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("result: "))
        .unwrap_or_else(|| panic!("missing eval result: {}", done.text));
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"))
}

fn serve(
    listener: tokio::net::TcpListener,
    pages: Vec<(&'static str, String)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let pages = pages.clone();
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let body = pages
                    .iter()
                    .find(|(route, _)| *route == path)
                    .map(|(_, body)| body.as_str())
                    .unwrap_or("");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    })
}

struct Fixture {
    browser: Browser,
    _dir: tempfile::TempDir,
    servers: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort();
        }
    }
}

impl Fixture {
    async fn start() -> Self {
        Self::start_with_frame_origins(false).await
    }

    async fn start_with_same_origin() -> Self {
        Self::start_with_frame_origins(true).await
    }

    async fn start_with_frame_origins(same_origin: bool) -> Self {
        let top = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let inner = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let top_port = top.local_addr().unwrap().port();
        let inner_port = inner.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{top_port}");
        let report = REPORT.replace("__TOP_ORIGIN__", &origin);
        let outer_origin = if same_origin {
            origin.clone()
        } else {
            format!("http://localhost:{top_port}")
        };
        let inner_origin = if same_origin {
            origin.clone()
        } else {
            format!("http://127.0.0.1:{inner_port}")
        };
        // Cross-origin hops are 127.0.0.1:A -> localhost:A -> 127.0.0.1:B.
        // The same-origin variant serves every hop from 127.0.0.1:A.
        let page = format!(
            r#"<!doctype html><body style="margin:0">
<script>
window.reports = {{}};
addEventListener('message', event => {{
  if (event.data && event.data.fixture === 'native-selection')
    window.reports[event.data.state.id] = event.data.state;
}});
</script>
<input id="plain" data-probe value="plainfixture"
 style="position:absolute;left:700px;top:40px;width:400px;height:36px;box-sizing:border-box;padding:4px;border:1px solid;font:20px monospace">
<div id="editor" data-probe contenteditable="true"
 style="position:absolute;left:700px;top:100px;width:400px;height:36px;box-sizing:border-box;padding:4px;border:1px solid;font:20px monospace">editorfixture</div>
<iframe id="outer" src="{outer_origin}/outer"
 style="position:absolute;left:40px;top:40px;border:0;width:600px;height:400px"></iframe>
{report}"#
        );
        let outer = format!(
            r#"<!doctype html><body style="margin:0"><iframe src="{inner_origin}/inner"
 style="position:absolute;left:30px;top:30px;border:0;width:500px;height:300px"></iframe>"#
        );
        let input = format!(
            r#"<!doctype html><body style="margin:0"><input id="nested" data-probe value="nestedfixture"
 style="position:absolute;left:20px;top:20px;width:400px;height:36px;box-sizing:border-box;padding:4px;border:1px solid;font:20px monospace">{report}"#
        );
        let servers = vec![
            serve(
                top,
                vec![("/", page), ("/outer", outer), ("/inner", input.clone())],
            ),
            serve(inner, vec![("/inner", input)]),
        ];
        let dir = tempfile::tempdir().unwrap();
        let browser = Browser::detect()
            .expect("Firefox required; set BRUH_FIREFOX if necessary")
            .with_profile(dir.path().join("profile"))
            .with_headless(std::env::var("BRUH_TEST_HEADFUL").as_deref() != Ok("1"))
            .with_shots_in(dir.path().join("shots"));
        let fixture = Self {
            browser,
            _dir: dir,
            servers,
        };
        call(
            &fixture.browser,
            json!({ "action": "navigate", "url": format!("{origin}/"), "screenshot": false }),
        )
        .await;
        for _ in 0..50 {
            if !fixture.state("nested").await.is_null() {
                return fixture;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("nested fixture did not load");
    }

    async fn state(&self, id: &str) -> Value {
        probe(
            &self.browser,
            &format!("JSON.stringify(window.reports[{id:?}] || null)"),
        )
        .await
    }

    async fn same_origin_chain(&self) -> Value {
        probe(
            &self.browser,
            "JSON.stringify([location.origin, document.getElementById('outer').contentWindow.location.origin, document.getElementById('outer').contentDocument.querySelector('iframe').contentWindow.location.origin])",
        )
        .await
    }

    async fn click(&self, x: i64, y: i64, count: usize) {
        call(
            &self.browser,
            json!({ "action": "click", "x": x, "y": y, "count": count, "screenshot": false }),
        )
        .await;
    }

    async fn key(&self, keys: &str) {
        call(
            &self.browser,
            json!({ "action": "key", "keys": keys, "screenshot": false }),
        )
        .await;
    }

    async fn type_text(&self, text: &str) {
        // Deliberately no ref: native focus and selection are the only target.
        call(
            &self.browser,
            json!({ "action": "type", "text": text, "screenshot": false }),
        )
        .await;
    }

    async fn close(&self) {
        call(&self.browser, json!({ "action": "close" })).await;
    }
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn ctrl_a_and_backspace_reach_nested_cross_origin_focus() {
    let fixture = Fixture::start().await;
    fixture.click(110, 108, 1).await;
    let focused = fixture.state("nested").await;
    fixture.key("ctrl+a").await;
    let selected = fixture.state("nested").await;
    fixture.key("Backspace").await;
    let erased = fixture.state("nested").await;
    fixture.close().await;

    assert_eq!(focused["focused"], true, "{focused}");
    assert_eq!(
        selected["start"], 0,
        "Ctrl+A did not reach the nested input: {selected}"
    );
    assert_eq!(
        selected["end"], 13,
        "Ctrl+A did not select the nested value: {selected}"
    );
    assert_eq!(
        erased["value"], "",
        "Backspace did not erase the selection: {erased}"
    );
    assert_eq!(erased["focused"], true, "{erased}");
    assert!(
        erased["keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["key"] == "Backspace" && event["trusted"] == true }),
        "no native Backspace reached the nested input: {erased}"
    );
}

async fn selected_text_is_replaced(id: &str, x: i64, y: i64, original: &str) {
    let fixture = Fixture::start().await;
    // Double-click establishes a native selection independently of key routing.
    fixture.click(x, y, 2).await;
    let selected = fixture.state(id).await;
    fixture.type_text("replacement").await;
    let replaced = fixture.state(id).await;
    fixture.close().await;

    assert_eq!(selected["focused"], true, "{selected}");
    assert_eq!(
        selected["start"], 0,
        "fixture did not select its word: {selected}"
    );
    assert_eq!(
        selected["end"],
        original.len(),
        "fixture did not select its word: {selected}"
    );
    assert_eq!(
        replaced["value"], "replacement",
        "type without ref destroyed native selection: {replaced}"
    );
    assert_eq!(replaced["focused"], true, "{replaced}");
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn no_ref_type_replaces_nested_cross_origin_selection() {
    selected_text_is_replaced("nested", 110, 108, "nestedfixture").await;
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn ctrl_a_then_no_ref_type_replaces_nested_cross_origin_value() {
    let fixture = Fixture::start().await;
    fixture.click(110, 108, 1).await;
    fixture.key("ctrl+a").await;
    let selected = fixture.state("nested").await;
    fixture.type_text("replacement").await;
    let replaced = fixture.state("nested").await;
    fixture.close().await;

    assert_eq!(selected["focused"], true, "{selected}");
    assert_eq!(
        selected["start"], 0,
        "Ctrl+A did not reach the nested input: {selected}"
    );
    assert_eq!(
        selected["end"], 13,
        "Ctrl+A did not select the nested value: {selected}"
    );
    assert_eq!(
        replaced["value"], "replacement",
        "Ctrl+A/type did not replace the nested value: {replaced}"
    );
    assert_eq!(replaced["focused"], true, "{replaced}");
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn ctrl_a_and_backspace_reach_nested_same_origin_focus() {
    let fixture = Fixture::start_with_same_origin().await;
    let origins = fixture.same_origin_chain().await;
    fixture.click(110, 108, 1).await;
    let focused = fixture.state("nested").await;
    fixture.key("ctrl+a").await;
    let selected = fixture.state("nested").await;
    fixture.key("Backspace").await;
    let erased = fixture.state("nested").await;
    fixture.close().await;

    eprintln!("same-origin Ctrl+A/Backspace fixture origins: {origins}");
    assert_eq!(
        origins[0], origins[1],
        "wrapper is not same-origin: {origins}"
    );
    assert_eq!(
        origins[0], origins[2],
        "inner is not same-origin: {origins}"
    );
    assert_eq!(focused["origin"], origins[0], "{focused}");
    assert_eq!(focused["focused"], true, "{focused}");
    assert_eq!(
        selected["start"], 0,
        "Ctrl+A did not reach the same-origin input: {selected}"
    );
    assert_eq!(
        selected["end"], 13,
        "Ctrl+A did not select the same-origin value: {selected}"
    );
    assert_eq!(
        erased["value"], "",
        "Backspace did not erase the selection: {erased}"
    );
    assert_eq!(erased["focused"], true, "{erased}");
    assert!(
        erased["keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["key"] == "Backspace" && event["trusted"] == true }),
        "no native Backspace reached the same-origin input: {erased}"
    );
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn ctrl_a_then_no_ref_type_replaces_nested_same_origin_value() {
    let fixture = Fixture::start_with_same_origin().await;
    let origins = fixture.same_origin_chain().await;
    fixture.click(110, 108, 1).await;
    fixture.key("ctrl+a").await;
    let selected = fixture.state("nested").await;
    fixture.type_text("replacement").await;
    let replaced = fixture.state("nested").await;
    fixture.close().await;

    eprintln!("same-origin Ctrl+A/type fixture origins: {origins}");
    assert_eq!(
        origins[0], origins[1],
        "wrapper is not same-origin: {origins}"
    );
    assert_eq!(
        origins[0], origins[2],
        "inner is not same-origin: {origins}"
    );
    assert_eq!(selected["origin"], origins[0], "{selected}");
    assert_eq!(selected["focused"], true, "{selected}");
    assert_eq!(
        selected["start"], 0,
        "Ctrl+A did not reach the same-origin input: {selected}"
    );
    assert_eq!(
        selected["end"], 13,
        "Ctrl+A did not select the same-origin value: {selected}"
    );
    assert_eq!(
        replaced["value"], "replacement",
        "Ctrl+A/type did not replace the same-origin value: {replaced}"
    );
    assert_eq!(replaced["focused"], true, "{replaced}");
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn no_ref_type_replaces_top_level_input_selection() {
    selected_text_is_replaced("plain", 720, 58, "plainfixture").await;
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn no_ref_type_replaces_contenteditable_selection() {
    selected_text_is_replaced("editor", 720, 118, "editorfixture").await;
}

async fn clicked_caret_is_preserved(id: &str, x: i64, y: i64, original: &str) {
    let fixture = Fixture::start().await;
    fixture.click(x, y, 1).await;
    let caret = fixture.state(id).await;
    fixture.type_text("prefix").await;
    let inserted = fixture.state(id).await;
    fixture.close().await;

    assert_eq!(caret["focused"], true, "{caret}");
    assert_eq!(
        caret["start"], 0,
        "fixture did not click the leading caret: {caret}"
    );
    assert_eq!(
        caret["end"], 0,
        "fixture did not click the leading caret: {caret}"
    );
    assert_eq!(
        inserted["value"],
        format!("prefix{original}"),
        "type without ref moved the native caret: {inserted}"
    );
    assert_eq!(inserted["focused"], true, "{inserted}");
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn no_ref_type_preserves_top_level_input_clicked_caret() {
    clicked_caret_is_preserved("plain", 705, 58, "plainfixture").await;
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn no_ref_type_preserves_contenteditable_clicked_caret() {
    clicked_caret_is_preserved("editor", 705, 118, "editorfixture").await;
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn no_ref_type_refuses_unfocused_and_detached_targets() {
    let fixture = Fixture::start().await;
    fixture.click(1200, 650, 1).await;
    let unfocused = attempt(
        &fixture.browser,
        json!({ "action": "type", "text": "nowhere", "screenshot": false }),
    )
    .await;
    fixture.click(110, 108, 1).await;
    assert_eq!(fixture.state("nested").await["focused"], true);
    probe(
        &fixture.browser,
        "JSON.stringify((document.getElementById('outer').remove(), true))",
    )
    .await;
    let detached = attempt(
        &fixture.browser,
        json!({ "action": "type", "text": "detached", "screenshot": false }),
    )
    .await;
    let untouched = probe(
        &fixture.browser,
        "JSON.stringify([document.getElementById('plain').value, document.getElementById('editor').textContent])",
    )
    .await;
    fixture.close().await;

    assert!(
        unfocused.is_error,
        "unfocused type claimed success: {}",
        unfocused.text
    );
    assert!(
        detached.is_error,
        "detached type claimed success: {}",
        detached.text
    );
    assert_eq!(untouched, json!(["plainfixture", "editorfixture"]));
}
