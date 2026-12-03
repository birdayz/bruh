//! Native input scheduling and event semantics, using only disposable local pages.
use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};

async fn call(browser: &Browser, args: Value) -> Done {
    let ToolOut::Done(done) = browser
        .run(args.clone(), &ToolCtx { cwd: ".".into() })
        .await
    else {
        panic!("browser deferred");
    };
    assert!(!done.is_error, "{args}: {}", done.text);
    done
}

async fn probe(browser: &Browser, expression: &str) -> Value {
    let done = call(
        browser,
        json!({"action":"eval", "script":format!("JSON.stringify({expression})")}),
    )
    .await;
    let raw = done
        .text
        .lines()
        .next()
        .unwrap()
        .strip_prefix("result: ")
        .unwrap();
    serde_json::from_str(raw).unwrap_or_else(|error| panic!("{error}: {}", done.text))
}

fn reference(text: &str, label: &str) -> String {
    let line = text
        .lines()
        .find(|line| line.contains(label))
        .unwrap_or_else(|| panic!("no {label}: {text}"));
    let (_, rest) = line.split_once("[ref_").unwrap();
    format!("ref_{}", rest.split_once(']').unwrap().0)
}

async fn fixture(html: &str) -> (tempfile::TempDir, Browser) {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("input.html");
    std::fs::write(&page, html).unwrap();
    let browser = Browser::detect()
        .expect("no firefox found; set BRUH_FIREFOX")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"))
        .with_headless(true);
    call(&browser, json!({"action":"navigate", "url":format!("file://{}", page.display()), "screenshot":false})).await;
    (dir, browser)
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn typing_is_paced_and_text_readback_does_not_commit_a_change() {
    let (_dir, browser) = fixture(
        r#"<!doctype html>
      <input id="field" aria-label="Text control">
      <textarea id="area" aria-label="Multiline control"></textarea>
      <div id="editor" contenteditable="true" aria-label="Editor control"></div>
      <button id="outside">Outside</button>
      <script>
        window.events = [];
        for (const kind of ['keydown','keyup','input','change','mousedown']) {
          document.addEventListener(kind, e => events.push({
            type: e.type, id: e.target.id, key: e.key ?? null,
            trusted: e.isTrusted, at: e.timeStamp
          }), true);
        }
      </script>"#,
    )
    .await;
    let read = call(&browser, json!({"action":"read_page"})).await;
    let outside = reference(&read.text, "\"Outside\"");
    for (id, label) in [
        ("field", "Text control"),
        ("area", "Multiline control"),
        ("editor", "Editor control"),
    ] {
        probe(&browser, "events = []").await;
        let target = reference(&read.text, label);
        call(
            &browser,
            json!({"action":"form_input", "ref":target, "value":"ab", "screenshot":false}),
        )
        .await;
        let events = probe(&browser, "events").await;
        let events = events.as_array().unwrap();
        assert!(events.iter().all(|e| e["trusted"] == true), "{events:?}");
        assert!(
            !events
                .iter()
                .any(|e| e["type"] == "change" || e["type"] == "mousedown"),
            "readback committed or clicked {id}: {events:?}"
        );
        assert_eq!(events.iter().filter(|e| e["type"] == "input").count(), 2);
        let keys: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "keydown" || e["type"] == "keyup")
            .collect();
        assert_eq!(keys.len(), 4, "{events:?}");
        assert_eq!(
            keys.iter()
                .map(|e| e["key"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["a", "a", "b", "b"]
        );
        for pair in keys.as_chunks::<2>().0 {
            assert!(
                pair[1]["at"].as_f64().unwrap() - pair[0]["at"].as_f64().unwrap() >= 10.0,
                "key had no hold: {keys:?}"
            );
        }
        assert!(
            keys[2]["at"].as_f64().unwrap() - keys[1]["at"].as_f64().unwrap() >= 15.0,
            "keys had no gap: {keys:?}"
        );
        assert_eq!(probe(&browser, "document.activeElement.id").await, id);

        call(
            &browser,
            json!({"action":"click", "ref":outside, "screenshot":false}),
        )
        .await;
        let changes = probe(&browser, "events.filter(e => e.type === 'change')").await;
        let changes = changes.as_array().unwrap();
        if id == "editor" {
            assert!(
                changes.is_empty(),
                "contenteditable got an invented change: {changes:?}"
            );
        } else {
            assert_eq!(changes.len(), 1, "{id}: {changes:?}");
            assert_eq!(changes[0]["id"], id);
            assert_eq!(changes[0]["trusted"], true);
        }
    }
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn clicks_move_over_time_hold_and_preserve_double_clicks() {
    let (_dir, browser) = fixture(r#"<!doctype html>
      <style>body { margin:0 } button { position:absolute;left:400px;top:300px;width:180px;height:80px }</style>
      <button id="target">Click target</button>
      <script>
        window.events = [];
        for (const kind of ['pointermove','mousedown','mouseup','click','dblclick','contextmenu']) {
          document.addEventListener(kind, e => {
            events.push({type:e.type, x:e.clientX, y:e.clientY, at:e.timeStamp, trusted:e.isTrusted, detail:e.detail});
            if (e.type === 'contextmenu') e.preventDefault();
          }, true);
        }
      </script>"#).await;
    call(
        &browser,
        json!({"action":"move", "x":10, "y":10, "screenshot":false}),
    )
    .await;
    probe(&browser, "events = []").await;
    let read = call(&browser, json!({"action":"read_page"})).await;
    let target = reference(&read.text, "Click target");
    call(
        &browser,
        json!({"action":"click", "ref":target, "count":2, "screenshot":false}),
    )
    .await;
    let events = probe(&browser, "events").await;
    let events = events.as_array().unwrap();
    assert!(events.iter().all(|e| e["trusted"] == true), "{events:?}");
    let moves: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "pointermove")
        .collect();
    assert!(moves.len() > 1, "pointer teleported: {events:?}");
    assert!(
        moves.first().unwrap()["x"] != moves.last().unwrap()["x"],
        "{moves:?}"
    );
    let presses: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "mousedown" || e["type"] == "mouseup")
        .collect();
    assert_eq!(presses.len(), 4, "{events:?}");
    for pair in presses.as_chunks::<2>().0 {
        assert!(
            pair[1]["at"].as_f64().unwrap() - pair[0]["at"].as_f64().unwrap() >= 20.0,
            "button had no hold: {presses:?}"
        );
    }
    assert!(
        presses[2]["at"].as_f64().unwrap() - presses[1]["at"].as_f64().unwrap() >= 40.0,
        "double-click had no gap: {presses:?}"
    );
    let clicks: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "click")
        .map(|e| e["detail"].as_u64().unwrap())
        .collect();
    assert_eq!(clicks, [1, 2]);
    assert_eq!(events.iter().filter(|e| e["type"] == "dblclick").count(), 1);
    call(
        &browser,
        json!({"action":"click", "ref":target, "button":"right", "screenshot":false}),
    )
    .await;
    assert_eq!(
        probe(
            &browser,
            "events.filter(e => e.type === 'contextmenu').length"
        )
        .await,
        1
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; a paced edit deliberately takes more than 30 seconds"]
async fn a_long_paced_edit_outlives_the_default_protocol_timeout() {
    let (_dir, browser) =
        fixture("<!doctype html><textarea aria-label='Long edit'></textarea>").await;
    let read = call(&browser, json!({"action":"read_page"})).await;
    let text = "x".repeat(650);
    call(&browser, json!({"action":"form_input", "ref":reference(&read.text, "Long edit"), "value":text, "screenshot":false})).await;
    assert_eq!(
        probe(&browser, "document.querySelector('textarea').value.length").await,
        650
    );
    call(&browser, json!({"action":"close"})).await;
}
