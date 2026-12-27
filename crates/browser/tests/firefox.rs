//! The end-to-end test: a real Firefox, driven through the tool the model sees.
//!
//! `#[ignore]`d, because the suite must pass with no browser installed and
//! nothing in `cargo test` may depend on a 300MB program starting. Run it with:
//!
//! ```text
//! cargo test -p bruh-browser -- --ignored --nocapture
//! ```
//!
//! No network: the page under test is a file on disk. What is being proved is
//! that the session is real — that a click in one call is still true in the
//! next one, which is the entire claim of a long-lived session.

use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};

/// The page a link leads to, with enough in it to be slow about arriving.
const NEXT: &str = r#"<!doctype html>
<html><head><title>the next page</title></head>
<body><h1 id="arrived">arrived-marker</h1></body></html>
"#;

const PAGE: &str = r#"<!doctype html>
<html><head><title>bruh test page</title><style>
  body { font: 16px sans-serif; margin: 0; padding: 20px; }
  #hit { position: absolute; left: 100px; top: 100px; width: 200px; height: 60px; }
  #field { position: absolute; left: 100px; top: 200px; width: 300px; height: 30px; }
  #editor { position: absolute; left: 100px; top: 250px; width: 300px; min-height: 30px; border: 1px solid; }
  #tall { height: 3000px; }
</style></head>
<body>
  <h1 id="heading">unique-marker-heading</h1>
  <button id="hit" onclick="document.getElementById('state').textContent = 'clicked ' + event.detail">press me</button>
  <input id="field" />
  <div id="editor" role="searchbox" aria-label="custom search" contenteditable="true"></div>
  <a id="follow" href="next.html"
     style="position:absolute;left:500px;top:300px">go to the next page</a>
  <a id="newtab" href="about:blank" target="_blank"
     style="position:absolute;left:500px;top:100px">open a tab</a>
  <button id="shout" onclick="alert('a real modal')"
          style="position:absolute;left:500px;top:200px">shout</button>
  <div id="state">untouched</div>
  <select id="pick" style="position:absolute;left:600px;top:200px">
    <option>Austria</option><option>Belgium</option><option>Croatia</option>
  </select>
  <label style="position:absolute;left:600px;top:250px">
    <input type="checkbox" id="agree"> agree
  </label>
  <!-- srcdoc inherits the parent's origin, so this frame is readable. A
       cross-origin frame is the other path, and it is counted, not read. -->
  <iframe id="inner" style="position:absolute;left:600px;top:520px;width:340px;height:90px;border:1px solid #999"
    srcdoc="&lt;button id='deep' style='margin:20px;padding:10px'&gt;deep button&lt;/button&gt;
            &lt;script&gt;document.getElementById('deep').addEventListener('click',
              () =&gt; parent.document.getElementById('state').textContent = 'deep clicked')&lt;/script&gt;"></iframe>
  <div id="veil" style="display:none;position:fixed;inset:0;background:rgba(0,0,0,.02)">
    <div id="veiltext" style="padding:20px">cookie notice</div>
  </div>
  <div id="tall"></div>
  <script>
    document.getElementById('hit').addEventListener('contextmenu', e => {
      e.preventDefault();
      document.getElementById('state').textContent = 'right-clicked';
    });
    document.getElementById('hit').addEventListener('mouseover', () => {
      document.getElementById('state').textContent = 'hovered';
    });
    document.getElementById('field').addEventListener('keydown', e => {
      if (e.key === 'Enter') document.getElementById('state').textContent = 'submitted';
    });
    const editor = document.getElementById('editor');
    editor.dataset.mouseDowns = '0';
    editor.dataset.inputs = '0';
    editor.addEventListener('mousedown', () => {
      editor.dataset.mouseDowns = String(Number(editor.dataset.mouseDowns) + 1);
    });
    editor.addEventListener('input', e => {
      editor.dataset.inputTrusted = e.isTrusted;
      editor.dataset.inputs = String(Number(editor.dataset.inputs) + 1);
      // Model the click/focus and first-input races of a framework editor: the
      // first edit is discarded in a microtask and must be observed and retried.
      if (!editor.dataset.droppedOnce) {
        editor.dataset.droppedOnce = 'true';
        setTimeout(() => { editor.textContent = ''; }, 0);
      }
    });
    console.error('page-said-boom');
  </script>
</body></html>
"#;

async fn call(b: &Browser, args: Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::path::PathBuf::from("."),
    };
    match b.run(args.clone(), &ctx).await {
        ToolOut::Done(d) => {
            assert!(!d.is_error, "{args} failed: {}", d.text);
            d
        }
        ToolOut::Deferred(_) => panic!("a browser action deferred"),
    }
}

/// The same, but a failure is the answer rather than a panic.
async fn attempt(b: &Browser, args: Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::path::PathBuf::from("."),
    };
    match b.run(args, &ctx).await {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("a browser action deferred"),
    }
}

/// Read a value out of the page, as a string.
/// Pull `ref_N` for the first line mentioning a marker.
fn ref_for(text: &str, marker: &str) -> String {
    let line = text
        .lines()
        .find(|l| l.contains(marker))
        .unwrap_or_else(|| panic!("no line for {marker} in:\n{text}"));
    let at = line
        .find("[ref_")
        .unwrap_or_else(|| panic!("no ref in {line}"));
    line[at + 1..line[at..].find(']').unwrap() + at].to_string()
}

async fn probe(b: &Browser, script: &str) -> String {
    probe_tab(b, script, 0).await
}

async fn probe_tab(b: &Browser, script: &str, tab: usize) -> String {
    let out = call(b, json!({ "action": "eval", "script": script, "tab": tab })).await;
    out.text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("result: "))
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn drives_a_real_firefox() {
    let Some(browser) = Browser::detect() else {
        panic!("no firefox found; set BRUH_FIREFOX");
    };

    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("page.html");
    std::fs::write(&page, PAGE).unwrap();
    std::fs::write(dir.path().join("next.html"), NEXT).unwrap();

    // 1. Navigate, and get a screenshot back the size of the coordinate space.
    let out = call(
        &browser,
        json!({ "action": "navigate", "url": format!("file://{}", page.display()) }),
    )
    .await;
    assert!(
        out.text.contains("bruh test page"),
        "no title: {}",
        out.text
    );
    assert_eq!(out.images.len(), 1, "navigate returned no screenshot");
    let shot = out
        .text
        .lines()
        .find(|l| l.starts_with("screenshot: "))
        .expect("no screenshot line");
    assert!(shot.contains("1280x800"), "wrong coordinate space: {shot}");
    // The bytes reached the model, and the copy reached the disk.
    assert!(!out.images[0].data.is_empty());
    assert_eq!(out.images[0].media_type, "image/png");

    // 2. The page as text.
    let text = call(&browser, json!({ "action": "text" })).await;
    assert!(
        text.text.contains("unique-marker-heading"),
        "page text missing: {}",
        text.text
    );
    assert!(
        text.images.is_empty(),
        "a read-only action took a screenshot"
    );

    // 3. Click where the button actually is, by its own reckoning.
    let box_ = probe(
        &browser,
        "JSON.stringify((r => [r.x + r.width/2, r.y + r.height/2])\
         (document.getElementById('hit').getBoundingClientRect()))",
    )
    .await;
    let centre: Vec<f64> = serde_json::from_str(&box_).expect(&box_);
    let (x, y) = (centre[0].round() as i64, centre[1].round() as i64);
    call(&browser, json!({ "action": "click", "x": x, "y": y })).await;
    assert_eq!(
        probe(&browser, "document.getElementById('state').textContent").await,
        "clicked 1"
    );

    // 4. A double click is one call, and the page can tell.
    call(
        &browser,
        json!({ "action": "click", "x": x, "y": y, "count": 2 }),
    )
    .await;
    assert_eq!(
        probe(&browser, "document.getElementById('state').textContent").await,
        "clicked 2"
    );

    // 5. Type into the field, which requires the click to have focused it —
    //    two calls, one session. This is the assertion the whole design is for.
    let field = probe(
        &browser,
        "JSON.stringify((r => [r.x + r.width/2, r.y + r.height/2])\
         (document.getElementById('field').getBoundingClientRect()))",
    )
    .await;
    let centre: Vec<f64> = serde_json::from_str(&field).expect(&field);
    call(
        &browser,
        json!({ "action": "click", "x": centre[0].round() as i64, "y": centre[1].round() as i64 }),
    )
    .await;
    call(&browser, json!({ "action": "type", "text": "hello bruh" })).await;
    assert_eq!(
        probe(&browser, "document.getElementById('field').value").await,
        "hello bruh"
    );

    // 6. A named key, in the element the previous call focused.
    call(&browser, json!({ "action": "key", "keys": "Enter" })).await;
    assert_eq!(
        probe(&browser, "document.getElementById('state').textContent").await,
        "submitted"
    );

    // 7. Scrolling moves the page.
    let rolled = call(&browser, json!({ "action": "scroll", "delta_y": 500 })).await;
    let scrolled: f64 = probe(&browser, "window.scrollY")
        .await
        .parse()
        .unwrap_or(0.0);
    assert!(scrolled > 100.0, "did not scroll: scrollY = {scrolled}");
    // The outcome is reported, and where it went — whether the wheel moved it
    // or, in a profile whose extension eats wheel events, the fallback did.
    assert!(rolled.text.contains("now at y="), "{}", rolled.text);

    // And a scroll over something which is not the page is measured on that
    // thing: the frame takes the wheel, and the report is about the frame.
    let frame = probe(
        &browser,
        "JSON.stringify((r => [r.x + r.width/2, r.y + r.height/2])\
         (document.getElementById('inner').getBoundingClientRect()))",
    )
    .await;
    let centre: Vec<f64> = serde_json::from_str(&frame).expect(&frame);
    let onto_frame = call(
        &browser,
        json!({ "action": "scroll", "x": centre[0].round() as i64, "y": centre[1].round() as i64, "delta_y": 300 }),
    )
    .await;
    assert!(
        onto_frame.text.contains("the frame") && !onto_frame.text.contains("the page"),
        "{}",
        onto_frame.text
    );

    // 8. Console output arrived on its own, while nothing was executing.
    let console = call(&browser, json!({ "action": "console" })).await;
    assert!(
        console.text.contains("page-said-boom"),
        "console was not captured: {}",
        console.text
    );

    // 9. Screenshots can be declined, and forced.
    let quiet = call(
        &browser,
        json!({ "action": "screenshot", "screenshot": false }),
    )
    .await;
    assert!(quiet.images.is_empty());
    let loud = call(&browser, json!({ "action": "text", "screenshot": true })).await;
    assert_eq!(loud.images.len(), 1);

    // 10. History.
    call(
        &browser,
        json!({ "action": "navigate", "url": "about:blank" }),
    )
    .await;
    call(&browser, json!({ "action": "back" })).await;
    assert!(
        probe(&browser, "document.title")
            .await
            .contains("bruh test page"),
        "back did not return to the page"
    );

    // 11. A failure is data, and the session survives it.
    let ctx = ToolCtx {
        cwd: std::path::PathBuf::from("."),
    };
    let bad = match browser
        .run(
            json!({ "action": "eval", "script": "nope.not.a.thing" }),
            &ctx,
        )
        .await
    {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("deferred"),
    };
    assert!(bad.is_error, "a throwing script reported success");
    assert!(
        !probe(&browser, "1 + 1").await.is_empty(),
        "session died on an error"
    );

    // 12. The claim the whole coordinate story rests on: the viewport really
    //     is what was asked for, at a ratio of 1, and the screenshot is that
    //     size. Asserted against the browser rather than against our own code.
    call(
        &browser,
        json!({ "action": "navigate", "url": format!("file://{}", page.display()) }),
    )
    .await;
    assert_eq!(probe(&browser, "window.innerWidth").await, "1280");
    assert_eq!(probe(&browser, "window.innerHeight").await, "800");
    assert_eq!(probe(&browser, "window.devicePixelRatio").await, "1");
    let shot = call(&browser, json!({ "action": "screenshot" })).await;
    assert!(shot.text.contains("(1280x800)"), "{}", shot.text);

    // 13. A screenshot is of the page as it is now, not as it was.
    let before = call(&browser, json!({ "action": "screenshot" })).await;
    call(
        &browser,
        json!({ "action": "eval", "script": "document.body.style.background = 'black'" }),
    )
    .await;
    let after = call(&browser, json!({ "action": "screenshot" })).await;
    assert_ne!(
        before.images[0].data, after.images[0].data,
        "the screenshot did not change when the page did"
    );

    // 14. Buttons and hovers, as the page sees them.
    let box_ = probe(
        &browser,
        "JSON.stringify((r => [r.x + r.width/2, r.y + r.height/2])\
         (document.getElementById('hit').getBoundingClientRect()))",
    )
    .await;
    let centre: Vec<f64> = serde_json::from_str(&box_).expect(&box_);
    let (x, y) = (centre[0].round() as i64, centre[1].round() as i64);

    call(&browser, json!({ "action": "move", "x": x, "y": y })).await;
    assert_eq!(
        probe(&browser, "document.getElementById('state').textContent").await,
        "hovered"
    );

    call(
        &browser,
        json!({ "action": "click", "x": x, "y": y, "button": "right" }),
    )
    .await;
    assert_eq!(
        probe(&browser, "document.getElementById('state').textContent").await,
        "right-clicked"
    );

    // 15. Text that is not ASCII. A model filling in a form writes accents and
    //     emoji, and a keystroke sent per byte types garbage.
    let field = probe(
        &browser,
        "JSON.stringify((r => [r.x + r.width/2, r.y + r.height/2])\
         (document.getElementById('field').getBoundingClientRect()))",
    )
    .await;
    let centre: Vec<f64> = serde_json::from_str(&field).expect(&field);
    call(
        &browser,
        json!({ "action": "click", "x": centre[0].round() as i64, "y": centre[1].round() as i64 }),
    )
    .await;
    call(&browser, json!({ "action": "key", "keys": "ctrl+a" })).await;
    call(&browser, json!({ "action": "type", "text": "héllo wörld" })).await;
    assert_eq!(
        probe(&browser, "document.getElementById('field').value").await,
        "héllo wörld"
    );

    // A crab is one code point and two UTF-16 units. WebDriver wants one code
    // point per key event, so this is the assertion that the split is by
    // character and that Firefox takes it.
    call(&browser, json!({ "action": "key", "keys": "ctrl+a" })).await;
    let crab = call(&browser, json!({ "action": "type", "text": "a🦀b" })).await;
    assert!(crab.text.contains("typed 3 characters"), "{}", crab.text);
    assert_eq!(
        probe(&browser, "document.getElementById('field').value").await,
        "a🦀b"
    );

    // 16. An uncaught exception is not a console.error, and is the thing worth
    //     surfacing when a page is broken.
    call(
        &browser,
        json!({ "action": "eval", "script": "setTimeout(() => { throw new Error('uncaught-marker') }, 0)" }),
    )
    .await;
    // Give the throw a turn of the event loop, on the page's clock rather than
    // ours: `awaitPromise` is what makes this a wait and not a guess.
    call(
        &browser,
        json!({ "action": "eval", "script": "new Promise(r => setTimeout(r, 200))" }),
    )
    .await;
    let console = call(&browser, json!({ "action": "console" })).await;
    assert!(
        console.text.contains("uncaught-marker"),
        "an uncaught exception never reached the console: {}",
        console.text
    );

    // 17. A modal dialog blocks every command in the browser, and no click can
    //     reach it. Without handling it, this call times out after 30s and the
    //     session never recovers — so the assertion is that it returns at all.
    let at = probe(
        &browser,
        "JSON.stringify((r => [r.x + r.width/2, r.y + r.height/2])\
         (document.getElementById('shout').getBoundingClientRect()))",
    )
    .await;
    let centre: Vec<f64> = serde_json::from_str(&at).expect(&at);
    let started = std::time::Instant::now();
    call(
        &browser,
        json!({ "action": "click", "x": centre[0].round() as i64, "y": centre[1].round() as i64 }),
    )
    .await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the dialog wedged the session for {:?}",
        started.elapsed()
    );
    let console = call(&browser, json!({ "action": "console" })).await;
    assert!(
        console.text.contains("a real modal"),
        "the dialog was answered but not reported: {}",
        console.text
    );
    // And the page is still usable afterwards.
    assert_eq!(probe(&browser, "1 + 1").await, "2");

    // 18. A tab opening is invisible in a screenshot. Firefox has to be the one
    //     that says so, not our idea of what it would say.
    let at = probe(
        &browser,
        "JSON.stringify((r => [r.x + r.width/2, r.y + r.height/2])\
         (document.getElementById('newtab').getBoundingClientRect()))",
    )
    .await;
    let centre: Vec<f64> = serde_json::from_str(&at).expect(&at);
    let opened = call(
        &browser,
        json!({ "action": "click", "x": centre[0].round() as i64, "y": centre[1].round() as i64 }),
    )
    .await;
    assert!(
        opened.text.contains("a new tab opened"),
        "a real target=_blank went unreported: {}",
        opened.text
    );

    let tabs = call(&browser, json!({ "action": "tabs" })).await;
    assert!(
        tabs.text.contains("0:") && tabs.text.contains("1:"),
        "{}",
        tabs.text
    );
    assert!(tabs.text.contains("(current)"), "{}", tabs.text);

    let switched = call(&browser, json!({ "action": "tab", "index": 1 })).await;
    // The result describes the tab switched to, not the one left behind.
    assert!(
        switched.text.contains("url: about:blank"),
        "switching reported the wrong tab: {}",
        switched.text
    );
    assert_eq!(switched.images.len(), 1);
    assert_eq!(probe_tab(&browser, "location.href", 1).await, "about:blank");
    // The explicitly targeted tab is pinned to the same coordinate space.
    assert_eq!(probe_tab(&browser, "window.innerWidth", 1).await, "1280");
    // Even matching ref-table positions in separate tabs cannot alias.
    call(
        &browser,
        json!({ "action": "eval", "tab": 1,
        "script": "document.body.innerHTML = '<button>other tab button</button>'" }),
    )
    .await;
    let other_read = call(&browser, json!({ "action": "read_page", "tab": 1 })).await;
    let other_ref = ref_for(&other_read.text, "other tab button");
    call(
        &browser,
        json!({ "action": "click", "tab": 1, "ref": other_ref }),
    )
    .await;
    let first_read = call(&browser, json!({ "action": "read_page" })).await;
    let first_ref = ref_for(&first_read.text, "press me");
    let failed = attempt(
        &browser,
        json!({ "action": "click", "tab": 1, "ref": first_ref }),
    )
    .await;
    assert!(
        failed.is_error,
        "cross-tab ref unexpectedly worked: {}",
        failed.text
    );

    call(&browser, json!({ "action": "tab", "index": 0 })).await;
    assert!(
        probe(&browser, "document.title")
            .await
            .contains("bruh test page"),
        "did not switch back"
    );

    // 19. What a click landed on. The classic silent failure is an overlay: the
    //     button is right there in the screenshot, the click reports success,
    //     and nothing happens. The browser knows what it hit; the model has to
    //     be told.
    let at = probe(
        &browser,
        "JSON.stringify((r => [r.x + r.width/2, r.y + r.height/2])\
         (document.getElementById('hit').getBoundingClientRect()))",
    )
    .await;
    let centre: Vec<f64> = serde_json::from_str(&at).expect(&at);
    let (bx, by) = (centre[0].round() as i64, centre[1].round() as i64);

    let clean = call(&browser, json!({ "action": "click", "x": bx, "y": by })).await;
    assert!(
        clean.text.contains("on button#hit \"press me\""),
        "did not report the element it hit: {}",
        clean.text
    );

    call(
        &browser,
        json!({ "action": "eval", "script": "document.getElementById('veil').style.display = 'block'" }),
    )
    .await;
    let veiled = call(&browser, json!({ "action": "click", "x": bx, "y": by })).await;
    assert!(
        veiled.text.contains("#veil"),
        "an overlay swallowed the click and nothing said so: {}",
        veiled.text
    );
    call(
        &browser,
        json!({ "action": "eval", "script": "document.getElementById('veil').style.display = 'none'" }),
    )
    .await;

    // Empty page reads as empty, not as a successful click.
    let nowhere = call(&browser, json!({ "action": "click", "x": 1270, "y": 60 })).await;
    assert!(
        nowhere.text.contains("html")
            || nowhere.text.contains("body")
            || nowhere.text.contains("nothing"),
        "{}",
        nowhere.text
    );

    // 20. A page that did not change is not photographed twice. This is the
    //     dominant cost of a session, and words are cheaper than pixels.
    // Change the pixels, so the next screenshot is genuinely new…
    call(
        &browser,
        json!({ "action": "eval", "script": "document.body.style.background = '#eee'" }),
    )
    .await;
    let fresh = call(&browser, json!({ "action": "move", "x": 900, "y": 700 })).await;
    assert_eq!(fresh.images.len(), 1, "a changed page was not photographed");
    // …and then do not change them.
    let same = call(&browser, json!({ "action": "move", "x": 901, "y": 700 })).await;
    assert!(
        same.images.is_empty(),
        "a still page was photographed twice: {}",
        same.text
    );
    assert!(same.text.contains("unchanged"), "{}", same.text);
    // Asking for one anyway gets one.
    let asked = call(&browser, json!({ "action": "screenshot" })).await;
    assert_eq!(
        asked.images.len(),
        1,
        "declined a screenshot that was asked for"
    );

    // 21. Refs. A coordinate is a guess read off a screenshot; a ref is the
    //     element. This is the whole point of the feature.
    let listing = call(&browser, json!({ "action": "read_page" })).await;
    assert!(
        listing.images.is_empty(),
        "a page read photographed the page"
    );
    for wanted in ["button \"press me\"", "[ref_", "combobox", "checkbox"] {
        assert!(
            listing.text.contains(wanted),
            "read_page missing {wanted}: {}",
            listing.text
        );
    }

    // Ref numbers are stable across reads: re-indexing per snapshot is what
    // makes a ref read one turn ago mean something else now.
    let button_ref = ref_for(&listing.text, "press me");
    let again = call(&browser, json!({ "action": "read_page" })).await;
    assert_eq!(
        button_ref,
        ref_for(&again.text, "press me"),
        "ref numbers moved between reads"
    );

    // Clicking by ref lands on the element, with no coordinates involved.
    call(&browser, json!({ "action": "eval", "script": "document.getElementById('state').textContent = 'untouched'" })).await;
    let by_ref = call(&browser, json!({ "action": "click", "ref": button_ref })).await;
    assert!(by_ref.text.contains(&button_ref), "{}", by_ref.text);
    assert_eq!(
        probe(&browser, "document.getElementById('state').textContent").await,
        "clicked 1"
    );

    // A ref under an overlay is refused, and nothing is clicked — the failure
    // mode `el.click()` would paper over.
    call(&browser, json!({ "action": "eval", "script": "document.getElementById('veil').style.display = 'block'" })).await;
    call(&browser, json!({ "action": "eval", "script": "document.getElementById('state').textContent = 'untouched'" })).await;
    let covered = match browser
        .run(json!({ "action": "click", "ref": button_ref }), &ctx)
        .await
    {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("deferred"),
    };
    assert!(
        covered.is_error,
        "clicked through an overlay: {}",
        covered.text
    );
    assert!(covered.text.contains("#veil"), "{}", covered.text);
    assert_eq!(
        probe(&browser, "document.getElementById('state').textContent").await,
        "untouched",
        "the click went through anyway"
    );
    call(&browser, json!({ "action": "eval", "script": "document.getElementById('veil').style.display = 'none'" })).await;

    // 22. A ref inside an iframe. Its rect is relative to that frame, so a
    //     click lands somewhere else entirely unless the frame's own offset is
    //     added. This is where ref implementations quietly break.
    let framed = call(&browser, json!({ "action": "read_page" })).await;
    assert!(
        framed.text.contains("deep button") && framed.text.contains("in frame"),
        "the frame's contents were not read: {}",
        framed.text
    );
    let deep = ref_for(&framed.text, "deep button");
    call(&browser, json!({ "action": "click", "ref": deep })).await;
    assert_eq!(
        probe(&browser, "document.getElementById('state').textContent").await,
        "deep clicked",
        "a ref inside a frame did not land on it"
    );

    // 23. form_input: a native <select> whose option list no click can reach,
    //     and a checkbox, both with the events a page actually listens for.
    let select_ref = ref_for(&framed.text, "combobox");
    let set = call(
        &browser,
        json!({ "action": "form_input", "ref": select_ref, "value": "Belgium" }),
    )
    .await;
    assert!(set.text.contains("Belgium"), "{}", set.text);
    assert_eq!(
        probe(&browser, "document.getElementById('pick').value").await,
        "Belgium"
    );

    let box_ref = ref_for(&framed.text, "checkbox");
    call(
        &browser,
        json!({ "action": "form_input", "ref": box_ref, "value": true }),
    )
    .await;
    assert_eq!(
        probe(&browser, "document.getElementById('agree').checked").await,
        "true"
    );
    // A boolean false clears it — `"false"` as a string would not.
    call(
        &browser,
        json!({ "action": "form_input", "ref": box_ref, "value": false }),
    )
    .await;
    assert_eq!(
        probe(&browser, "document.getElementById('agree').checked").await,
        "false"
    );

    // A custom editor has no useful `.value`. It must receive the same trusted
    // keyboard input as a user rather than a property assignment that only looks
    // successful to the automation script.
    let editor_ref = ref_for(&framed.text, "custom search");
    call(
        &browser,
        json!({ "action": "form_input", "ref": editor_ref, "value": "Martin" }),
    )
    .await;
    assert_eq!(
        probe(&browser, "document.getElementById('editor').innerText").await,
        "Martin"
    );
    assert_eq!(
        probe(
            &browser,
            "document.getElementById('editor').dataset.inputTrusted"
        )
        .await,
        "true"
    );
    assert_eq!(
        probe(
            &browser,
            "document.getElementById('editor').dataset.mouseDowns"
        )
        .await,
        "0",
        "form_input clicked an editor which can rerender on click"
    );
    assert_eq!(
        probe(&browser, "document.getElementById('editor').dataset.inputs").await,
        "12",
        "six characters should produce six input events on each of two attempts"
    );

    // 24. A whole form in one call, and an off-screen element listed without
    //     scrolling to it — the two things Playwright MCP did in fewer calls.
    let whole = call(&browser, json!({ "action": "read_page" })).await;
    // `#follow` is a link far down the page; the default read has to name it
    // without anyone scrolling first.
    assert!(
        whole.text.contains("go to the next page"),
        "an off-screen element was not listed: {}",
        whole.text
    );

    let field_ref = ref_for(&whole.text, "textbox");
    let pick_ref = ref_for(&whole.text, "combobox");
    let agree_ref = ref_for(&whole.text, "checkbox");
    let filled = call(
        &browser,
        json!({ "action": "form_fill", "fields": [
            { "ref": field_ref, "value": "one call" },
            { "ref": pick_ref, "value": "Croatia" },
            { "ref": agree_ref, "value": true },
        ]}),
    )
    .await;
    assert!(filled.text.contains("set "), "{}", filled.text);
    assert_eq!(
        probe(&browser, "document.getElementById('field').value").await,
        "one call"
    );
    assert_eq!(
        probe(&browser, "document.getElementById('pick').value").await,
        "Croatia"
    );
    assert_eq!(
        probe(&browser, "document.getElementById('agree').checked").await,
        "true"
    );

    // A ref that has gone stops the fill, and says what it managed first.
    let stopped = match browser
        .run(
            json!({ "action": "form_fill", "fields": [
                { "ref": field_ref, "value": "again" },
                { "ref": "ref_9999", "value": "nope" },
            ]}),
            &ctx,
        )
        .await
    {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("deferred"),
    };
    assert!(stopped.is_error, "{}", stopped.text);
    assert!(stopped.text.contains("before that"), "{}", stopped.text);
    // The field before the bad one really was set.
    assert_eq!(
        probe(&browser, "document.getElementById('field').value").await,
        "again"
    );

    // 25. A click that navigates. The screenshot and the URL must describe the
    //     page the click produced, not the one it left — a model told its click
    //     did nothing clicks again.
    call(&browser, json!({ "action": "tab", "index": 0 })).await;
    call(
        &browser,
        json!({ "action": "navigate", "url": format!("file://{}", page.display()) }),
    )
    .await;
    let at = probe(
        &browser,
        "JSON.stringify((r => [r.x + r.width/2, r.y + r.height/2])\
         (document.getElementById('follow').getBoundingClientRect()))",
    )
    .await;
    let centre: Vec<f64> = serde_json::from_str(&at).expect(&at);
    let followed = call(
        &browser,
        json!({ "action": "click", "x": centre[0].round() as i64, "y": centre[1].round() as i64 }),
    )
    .await;
    assert!(
        followed.text.contains("next.html"),
        "the click was photographed before the page arrived: {}",
        followed.text
    );
    assert!(
        followed.text.contains("title: the next page"),
        "{}",
        followed.text
    );
    assert_eq!(probe(&browser, "document.readyState").await, "complete");

    // 26. And it shuts down when asked.
    let closed = call(&browser, json!({ "action": "close" })).await;
    assert_eq!(closed.text, "browser closed");
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn a_click_waits_for_an_spa_to_reach_stable_dom() {
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .expect("no firefox found; set BRUH_FIREFOX")
        .with_profile(dir.path().join("profile"))
        .with_headless(true);
    let page = dir.path().join("spa.html");
    std::fs::write(
        &page,
        r#"<!doctype html><body>
          <button id="slow">slow update</button><div id="state">before</div>
          <script>
            document.getElementById('slow').addEventListener('click', () => {
              document.getElementById('state').textContent = 'loading later state';
              setTimeout(() => {
                document.getElementById('state').textContent = 'later state arrived';
                const arrived = document.createElement('button');
                arrived.textContent = 'late action';
                document.body.appendChild(arrived);
              }, 450);
            });
          </script>
        </body>"#,
    )
    .unwrap();

    call(
        &browser,
        json!({ "action": "navigate", "url": format!("file://{}", page.display()) }),
    )
    .await;
    let read = call(&browser, json!({ "action": "read_page" })).await;
    let slow_ref = ref_for(&read.text, "slow update");
    let clicked = call(
        &browser,
        json!({ "action": "click", "ref": slow_ref, "screenshot": false }),
    )
    .await;

    // The second render is deliberately beyond the old fixed 300ms delay. The
    // result's automatic element list must describe the DOM after it arrives.
    assert!(
        clicked.text.contains("late action"),
        "captured the SPA's intermediate DOM: {}",
        clicked.text
    );
    assert_eq!(
        probe(&browser, "document.getElementById('state').textContent").await,
        "later state arrived"
    );
    call(&browser, json!({ "action": "close" })).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn contenteditable_input_is_verified_and_retried_without_a_focus_click() {
    let browser = Browser::detect().expect("no firefox found; set BRUH_FIREFOX");
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("page.html");
    std::fs::write(&page, PAGE).unwrap();
    std::fs::write(dir.path().join("next.html"), NEXT).unwrap();

    call(
        &browser,
        json!({ "action": "navigate", "url": format!("file://{}", page.display()) }),
    )
    .await;
    let read = call(&browser, json!({ "action": "read_page" })).await;
    let editor_ref = ref_for(&read.text, "custom search");
    call(
        &browser,
        json!({ "action": "form_input", "ref": editor_ref, "value": "Martin" }),
    )
    .await;

    assert_eq!(
        probe(&browser, "document.getElementById('editor').innerText").await,
        "Martin"
    );
    assert_eq!(
        probe(
            &browser,
            "document.getElementById('editor').dataset.mouseDowns"
        )
        .await,
        "0"
    );
    assert_eq!(
        probe(&browser, "document.getElementById('editor').dataset.inputs").await,
        "12"
    );
    call(&browser, json!({ "action": "close" })).await;
}

/// A composer that sends on Enter — the shape of every chat box and prompt
/// field on the web — plus the two neighbours that make the newline awkward:
/// a single-line `<input>` in a form, and a composer with the inverted
/// binding, where Shift+Enter is the one that sends.
const COMPOSER: &str = r#"<!doctype html><body>
  <textarea id="plain" rows="4" cols="40"></textarea>
  <textarea id="chat" rows="4" cols="40" aria-label="prompt"></textarea>
  <div id="rich" role="textbox" aria-label="rich prompt" contenteditable="true"
       style="border:1px solid;min-height:60px;width:300px"></div>
  <form id="form" onsubmit="log('form submitted'); return false">
    <input id="single" aria-label="single line" />
    <textarea id="inform" aria-label="in a form"></textarea>
  </form>
  <textarea id="inverted" rows="4" cols="40" aria-label="inverted composer"></textarea>
  <div id="sent">nothing sent</div>
  <script>
    const log = [];
    const record = s => {
      log.push(s);
      document.getElementById('sent').textContent = JSON.stringify(log);
    };
    const send = el => {
      record(el.value !== undefined ? el.value : el.innerText);
      if (el.value !== undefined) el.value = ''; else el.innerHTML = '';
    };
    for (const id of ['chat', 'rich']) {
      document.getElementById(id).addEventListener('keydown', e => {
        if (e.key === 'Enter' && !e.shiftKey) {
          e.preventDefault();
          send(e.currentTarget);
        }
      });
    }
    // The other convention: Enter breaks the line, Shift+Enter sends.
    document.getElementById('inverted').addEventListener('keydown', e => {
      if (e.key === 'Enter' && e.shiftKey) {
        e.preventDefault();
        send(e.currentTarget);
      }
    });
  </script>
</body>"#;

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn multiline_form_input_does_not_submit_a_composer() {
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .expect("no firefox found; set BRUH_FIREFOX")
        .with_profile(dir.path().join("profile"))
        .with_headless(true);
    let page = dir.path().join("composer.html");
    std::fs::write(&page, COMPOSER).unwrap();

    call(
        &browser,
        json!({ "action": "navigate", "url": format!("file://{}", page.display()) }),
    )
    .await;
    let read = call(&browser, json!({ "action": "read_page" })).await;

    // A plain textarea: newlines are newlines, including a trailing newline and
    // leading/trailing spaces.
    let plain = ref_for(&read.text, "textbox");
    let set = attempt(
        &browser,
        json!({ "action": "form_input", "ref": plain, "value": " one\n\ntwo\n" }),
    )
    .await;
    assert!(!set.is_error, "plain textarea: {}", set.text);
    assert_eq!(
        probe(
            &browser,
            "JSON.stringify(document.getElementById('plain').value)"
        )
        .await,
        "\" one\\n\\ntwo\\n\""
    );

    // The composer: the same value, and nothing may be sent on the way.
    let chat = ref_for(&read.text, "prompt");
    let set = attempt(
        &browser,
        json!({ "action": "form_input", "ref": chat, "value": "one\n\ntwo" }),
    )
    .await;
    assert!(!set.is_error, "composer: {}", set.text);
    assert_eq!(
        probe(
            &browser,
            "JSON.stringify(document.getElementById('chat').value)"
        )
        .await,
        "\"one\\n\\ntwo\""
    );
    assert_eq!(
        probe(&browser, "document.getElementById('sent').textContent").await,
        "nothing sent",
        "form_input submitted the composer instead of typing into it"
    );

    // And the contenteditable flavour of the same box.
    let rich = ref_for(&read.text, "rich prompt");
    let set = attempt(
        &browser,
        json!({ "action": "form_input", "ref": rich, "value": "one\n\ntwo" }),
    )
    .await;
    assert!(!set.is_error, "rich composer: {}", set.text);
    assert_eq!(
        probe(
            &browser,
            "JSON.stringify(document.getElementById('rich').innerText.trim())"
        )
        .await,
        "\"one\\n\\ntwo\""
    );
    assert_eq!(
        probe(&browser, "document.getElementById('sent').textContent").await,
        "nothing sent",
        "form_input submitted the rich composer instead of typing into it"
    );

    // `type` is the deliberate keystroke path: there a newline is still Enter,
    // which is how a model submits a search box. With a `ref` that submit is
    // reported as what it is rather than failing its own readback — the field
    // the page just cleared — and the Enter is pressed once, not retried.
    let typed = attempt(
        &browser,
        json!({ "action": "type", "ref": chat, "text": "three\n", "screenshot": false }),
    )
    .await;
    assert!(
        !typed.is_error,
        "type with a trailing newline: {}",
        typed.text
    );
    assert!(
        typed.text.contains("the last of them Enter"),
        "the submit was not described: {}",
        typed.text
    );
    assert_eq!(
        probe(&browser, "document.getElementById('sent').textContent").await,
        // `type` appends, so the box sent what form_input left plus the new
        // text — as one submission, not two.
        "[\"one\\n\\ntwothree\"]",
        "`type` must press Enter exactly once — a retry submits twice"
    );

    // A single-line <input> cannot hold a newline: Firefox drops it and submits
    // the form around the field. Refused before a key is sent, so there is no
    // half-typed value and no submission to undo.
    let read = call(&browser, json!({ "action": "read_page" })).await;
    let single = ref_for(&read.text, "single line");
    let refused = attempt(
        &browser,
        json!({ "action": "form_input", "ref": single, "value": "a\nb" }),
    )
    .await;
    assert!(refused.is_error, "a newline into an <input> was accepted");
    assert!(
        refused.text.contains("single-line"),
        "unhelpful refusal: {}",
        refused.text
    );
    assert_eq!(
        probe(
            &browser,
            "JSON.stringify(document.getElementById('single').value)"
        )
        .await,
        "\"\"",
        "the refusal typed into the field anyway"
    );
    assert!(
        !probe(&browser, "document.getElementById('sent').textContent")
            .await
            .contains("form submitted"),
        "the refusal submitted the form"
    );

    // Single-line input: leading and trailing spaces survive readback verification.
    let set = attempt(
        &browser,
        json!({ "action": "form_input", "ref": single, "value": " foo " }),
    )
    .await;
    assert!(!set.is_error, "single-line whitespace: {}", set.text);
    assert_eq!(
        probe(
            &browser,
            "JSON.stringify(document.getElementById('single').value)"
        )
        .await,
        "\" foo \""
    );
    let appended = attempt(
        &browser,
        json!({ "action": "type", "ref": single, "text": "bar ", "screenshot": false }),
    )
    .await;
    assert!(!appended.is_error, "append whitespace: {}", appended.text);
    assert_eq!(
        probe(
            &browser,
            "JSON.stringify(document.getElementById('single').value)"
        )
        .await,
        "\" foo bar \""
    );

    // A <textarea> in the same form takes the newline without submitting it.
    let inform = ref_for(&read.text, "in a form");
    let set = attempt(
        &browser,
        json!({ "action": "form_input", "ref": inform, "value": "x\ny" }),
    )
    .await;
    assert!(!set.is_error, "textarea in a form: {}", set.text);
    assert!(
        !probe(&browser, "document.getElementById('sent').textContent")
            .await
            .contains("form submitted"),
        "Shift+Enter submitted the form around a textarea"
    );

    // The inverted composer, where Shift+Enter is the send: there is no key
    // that works, so it must fail loudly with what the field holds — and send
    // once rather than twice, because nothing with a newline is retried.
    let inverted = ref_for(&read.text, "inverted composer");
    let failed = attempt(
        &browser,
        json!({ "action": "form_input", "ref": inverted, "value": "four\nfive" }),
    )
    .await;
    assert!(failed.is_error, "an inverted composer looked like success");
    assert!(
        failed.text.contains("field reads \"five\"") && failed.text.contains("not retried"),
        "unhelpful failure: {}",
        failed.text
    );
    assert_eq!(
        probe(&browser, "document.getElementById('sent').textContent").await,
        "[\"one\\n\\ntwothree\",\"four\"]",
        "the failed edit was retried and sent twice"
    );

    call(&browser, json!({ "action": "close" })).await;
}

/// The shapes real sites are made of, none of which the first version of
/// `read_page` could name: labelled fields, web components, an icon link, a
/// disabled button, a field with a value in it, and a password.
const REAL_SHAPES: &str = r##"<!doctype html><html><body>
  <form>
    <label for="email">Email address</label><input id="email" type="email" />
    <label for="pw">Password</label><input id="pw" type="password" />
    <label>Remember me <input id="rem" type="checkbox" /></label>
    <span id="lbl">Search the catalogue</span>
    <input id="aria" aria-labelledby="lbl" />
    <button type="submit">Sign in</button>
  </form>
  <label for="pre">Full name</label><input id="pre" value="Ada Lovelace" />
  <my-widget></my-widget>
  <my-outer></my-outer>
  <button id="off" aria-disabled="true">Continue</button>
  <a id="imglink" href="#x"><img src="data:image/gif;base64,R0lGODlhAQABAAAAACw=" alt="Home page" width="20" height="20"></a>
  <button id="icon"><svg width="16" height="16"><title>Close</title><rect width="16" height="16"/></svg></button>
  <div id="scroller" style="height:100px;overflow:auto;border:1px solid"><div style="height:1000px">long list</div></div>
  <script>
    const w = document.querySelector('my-widget').attachShadow({mode: 'open'});
    w.innerHTML = `<button id="deep">Shadow button</button>
                   <label for="si">Shadow field</label><input id="si">`;
    w.getElementById('deep').addEventListener('click', () => { document.title = 'shadow clicked'; });
    const o = document.querySelector('my-outer').attachShadow({mode: 'open'});
    o.innerHTML = '<my-inner></my-inner>';
    const i = o.querySelector('my-inner').attachShadow({mode: 'open'});
    i.innerHTML = '<button id="deeper">Nested shadow button</button>';
    i.getElementById('deeper').addEventListener('click', () => { document.title = 'nested clicked'; });
  </script>
</body></html>"##;

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn read_page_names_what_a_screen_reader_would_and_sees_into_components() {
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .expect("no firefox found; set BRUH_FIREFOX")
        .with_profile(dir.path().join("profile"))
        .with_headless(true);
    let page = dir.path().join("shapes.html");
    std::fs::write(&page, REAL_SHAPES).unwrap();
    call(
        &browser,
        json!({ "action": "navigate", "url": format!("file://{}", page.display()) }),
    )
    .await;
    let read = call(&browser, json!({ "action": "read_page" })).await;

    // Names, the way the accessibility tree resolves them.
    for expected in [
        "email \"Email address\" [ref_",          // <label for>
        "password \"Password\" [ref_",            // ...and never its value
        "checkbox \"Remember me\" [ref_",         // a wrapping <label>, not "on"
        "textbox \"Search the catalogue\" [ref_", // aria-labelledby
        "textbox \"Full name\" [ref_",            // the label, with the value apart:
        "] = \"Ada Lovelace\"",
        "button \"Shadow button\" [ref_", // inside a web component
        "textbox \"Shadow field\" [ref_",
        "button \"Nested shadow button\" [ref_", // two components deep
        "button \"Continue\" [ref_",             // aria-disabled is listed, and marked
        "] (disabled)",
        "link \"Home page\" [ref_", // an image's alt
        "button \"Close\" [ref_",   // an SVG's <title>
    ] {
        assert!(
            read.text.contains(expected),
            "missing {expected:?} in:\n{}",
            read.text
        );
    }
    assert!(!read.text.contains("checkbox \"on\""), "{}", read.text);

    // A component's controls are as usable as anyone else's.
    let shadow = ref_for(&read.text, "Shadow button");
    call(
        &browser,
        json!({ "action": "click", "ref": shadow, "screenshot": false }),
    )
    .await;
    assert_eq!(probe(&browser, "document.title").await, "shadow clicked");
    let nested = ref_for(&read.text, "Nested shadow button");
    call(
        &browser,
        json!({ "action": "click", "ref": nested, "screenshot": false }),
    )
    .await;
    assert_eq!(probe(&browser, "document.title").await, "nested clicked");
    let field = ref_for(&read.text, "Shadow field");
    let set = call(
        &browser,
        json!({ "action": "form_input", "ref": field, "value": "into the shadow" }),
    )
    .await;
    assert!(set.text.contains("is now into the shadow"), "{}", set.text);
    assert_eq!(
        probe(
            &browser,
            "document.querySelector('my-widget').shadowRoot.getElementById('si').value"
        )
        .await,
        "into the shadow"
    );

    // A password is compared in full and shown to no one: the result is a
    // transcript line and a session file.
    let pw = ref_for(&read.text, "password \"Password\"");
    let set = call(
        &browser,
        json!({ "action": "form_input", "ref": pw, "value": "hunter2-secret" }),
    )
    .await;
    assert!(
        !set.text.contains("hunter2"),
        "a password was echoed: {}",
        set.text
    );
    assert!(
        set.text.contains("14 characters, not shown"),
        "{}",
        set.text
    );
    assert_eq!(
        probe(&browser, "document.getElementById('pw').value").await,
        "hunter2-secret"
    );
    let again = call(&browser, json!({ "action": "read_page" })).await;
    assert!(
        again.text.contains(&format!(
            "password \"Password\" [{}] = (filled)",
            ref_for(&read.text, "Password")
        )),
        "{}",
        again.text
    );
    assert!(!again.text.contains("hunter2"), "{}", again.text);

    // The page as text includes what the components say.
    let text = call(&browser, json!({ "action": "text" })).await;
    assert!(text.text.contains("[in <my-widget>]"), "{}", text.text);
    assert!(text.text.contains("Shadow button"), "{}", text.text);
    assert!(text.text.contains("Nested shadow button"), "{}", text.text);

    // A wheel over an inner scroller is measured on the inner scroller.
    let inner = probe(
        &browser,
        "JSON.stringify((r => [r.x + r.width/2, r.y + r.height/2])\
         (document.getElementById('scroller').getBoundingClientRect()))",
    )
    .await;
    let centre: Vec<f64> = serde_json::from_str(&inner).expect(&inner);
    let rolled = call(
        &browser,
        json!({ "action": "scroll", "x": centre[0].round() as i64, "y": centre[1].round() as i64, "delta_y": 300, "screenshot": false }),
    )
    .await;
    // How far a wheel notch moves an inner scroller is Firefox's business;
    // that it moved, that the report is about it, and that the page stayed
    // put are ours.
    assert!(rolled.text.contains("div#scroller"), "{}", rolled.text);
    assert!(rolled.text.contains("now at y="), "{}", rolled.text);
    assert!(!rolled.text.contains("the page"), "{}", rolled.text);
    let inner_top: f64 = probe(&browser, "document.getElementById('scroller').scrollTop")
        .await
        .parse()
        .unwrap();
    assert!(inner_top > 0.0);
    assert_eq!(probe(&browser, "window.scrollY").await, "0");

    call(&browser, json!({ "action": "close" })).await;
}

/// The inputs a caret cannot set: files, dates, ranges, colours.
const PICKERS: &str = r##"<!doctype html><body>
  <label for="one">One file</label><input id="one" type="file" />
  <label for="many">Many files</label><input id="many" type="file" multiple />
  <label for="when">Date</label><input id="when" type="date" />
  <label for="how">Volume</label><input id="how" type="range" min="0" max="100" value="10" />
  <label for="hue">Colour</label><input id="hue" type="color" />
  <label for="pick">Country</label><select id="pick"><option>Austria</option><option>Belgium</option></select>
  <div id="log"></div>
  <script>
    for (const id of ['one', 'many', 'when', 'how', 'hue']) {
      const el = document.getElementById(id);
      el.addEventListener('change', () => { document.getElementById('log').textContent += id + ':change '; });
      el.addEventListener('input', () => { document.getElementById('log').textContent += id + ':input '; });
    }
  </script>
</body>"##;

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn form_input_sets_files_and_pickers_which_no_keystroke_can() {
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .expect("no firefox found; set BRUH_FIREFOX")
        .with_profile(dir.path().join("profile"))
        .with_headless(true);
    let page = dir.path().join("pickers.html");
    std::fs::write(&page, PICKERS).unwrap();
    std::fs::write(dir.path().join("a.txt"), "aaa").unwrap();
    std::fs::write(dir.path().join("b.txt"), "bbb").unwrap();
    let ctx = ToolCtx {
        cwd: dir.path().to_path_buf(),
    };
    // Relative paths resolve against the tool's working directory.
    let run = |args: Value| async {
        match browser.run(args, &ctx).await {
            ToolOut::Done(d) => d,
            ToolOut::Deferred(_) => panic!("deferred"),
        }
    };

    run(json!({ "action": "navigate", "url": format!("file://{}", page.display()) })).await;
    let read = run(json!({ "action": "read_page" })).await;
    let one = ref_for(&read.text, "One file");
    let many = ref_for(&read.text, "Many files");

    // A click on a file input would open a native dialog and hang the session.
    let clicked = run(json!({ "action": "click", "ref": one, "screenshot": false })).await;
    assert!(clicked.is_error, "{}", clicked.text);
    assert!(
        clicked.text.contains("file input") && clicked.text.contains("form_input"),
        "{}",
        clicked.text
    );

    let set = run(json!({ "action": "form_input", "ref": one, "value": "a.txt" })).await;
    assert!(!set.is_error, "{}", set.text);
    assert!(set.text.contains("is now a.txt"), "{}", set.text);
    let set =
        run(json!({ "action": "form_input", "ref": many, "value": ["a.txt", "b.txt"] })).await;
    assert!(!set.is_error, "{}", set.text);
    assert!(set.text.contains("is now a.txt, b.txt"), "{}", set.text);
    // The protocol fires the events; once each, and none from us on top.
    assert_eq!(
        probe(&browser, "document.getElementById('log').textContent").await,
        "one:input one:change many:input many:change "
    );
    let refused =
        run(json!({ "action": "form_input", "ref": one, "value": ["a.txt", "b.txt"] })).await;
    assert!(
        refused.is_error && refused.text.contains("takes one file"),
        "{}",
        refused.text
    );
    let missing = run(json!({ "action": "form_input", "ref": one, "value": "nope.txt" })).await;
    assert!(
        missing.is_error && missing.text.contains("no file at"),
        "{}",
        missing.text
    );

    // Pickers take their canonical value, fire the events a page listens for,
    // and refuse a value the browser would silently drop.
    let when = ref_for(&read.text, "Date");
    let set = run(json!({ "action": "form_input", "ref": when, "value": "2024-03-15" })).await;
    assert!(set.text.contains("is now 2024-03-15"), "{}", set.text);
    let bad = run(json!({ "action": "form_input", "ref": when, "value": "15/03/2024" })).await;
    assert!(
        bad.is_error && bad.text.contains("YYYY-MM-DD"),
        "{}",
        bad.text
    );
    assert!(
        !bad.text.contains("read_page"),
        "wrong advice: {}",
        bad.text
    );
    let how = ref_for(&read.text, "Volume");
    let set = run(json!({ "action": "form_input", "ref": how, "value": 70 })).await;
    assert!(set.text.contains("is now 70"), "{}", set.text);
    let hue = ref_for(&read.text, "Colour");
    let set = run(json!({ "action": "form_input", "ref": hue, "value": "#ff0000" })).await;
    assert!(set.text.contains("is now #ff0000"), "{}", set.text);
    assert_eq!(
        probe(
            &browser,
            "JSON.stringify(['when','how','hue'].map(i => document.getElementById(i).value))"
        )
        .await,
        "[\"2024-03-15\",\"70\",\"#ff0000\"]"
    );
    assert!(
        probe(&browser, "document.getElementById('log').textContent")
            .await
            .ends_with("when:input when:change how:input how:change hue:input hue:change ")
    );

    // A select that has no such option says what it does have, and does not
    // send the model off to re-read a page which has not changed.
    let pick = ref_for(&read.text, "Country");
    let none = run(json!({ "action": "form_input", "ref": pick, "value": "Croatia" })).await;
    assert!(
        none.is_error && none.text.contains("options are: Austria, Belgium"),
        "{}",
        none.text
    );
    assert!(!none.text.contains("read_page"), "{}", none.text);

    // And the list shows what the pickers hold.
    let again = run(json!({ "action": "read_page" })).await;
    assert!(
        again.text.contains(&format!(
            "date \"Date\" [{}] = \"2024-03-15\"",
            ref_for(&read.text, "Date")
        )),
        "{}",
        again.text
    );
    assert!(
        again.text.contains(&format!(
            "range \"Volume\" [{}] = \"70\"",
            ref_for(&read.text, "Volume")
        )),
        "{}",
        again.text
    );
    assert!(
        again.text.contains(&format!(
            "combobox \"Country\" [{}] = \"Austria\"",
            ref_for(&read.text, "Country")
        )),
        "{}",
        again.text
    );

    run(json!({ "action": "close" })).await;
}

/// A file input in a same-origin frame — Google Payments' identity check, a
/// widget frame from the page's own origin — is listed "(in frame)", and its
/// ref takes files. The protocol resolves an element only in the browsing
/// context that owns it, so files handed over in the tab were refused: "no
/// such element", for an element plainly there.
#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn form_input_sets_files_in_a_same_origin_frame() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let body = if request.starts_with("GET /widget ") {
                    "<!doctype html><body><label for='id-photo'>Photo of your ID</label>\
                     <input id='id-photo' type='file' \
                     onchange='parent.document.title = \"got \" + this.files[0].name'>"
                } else {
                    "<!doctype html><title>activity</title><body>\
                     <iframe id='fixFlowWidget' src='/widget' style='width:600px;height:300px'></iframe>"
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
        .expect("no firefox found; set BRUH_FIREFOX")
        .with_profile(dir.path().join("profile"))
        .with_headless(true);
    std::fs::write(dir.path().join("id.jpg"), "not really a photo").unwrap();
    let ctx = ToolCtx {
        cwd: dir.path().to_path_buf(),
    };
    let run = |args: Value| async {
        match browser.run(args, &ctx).await {
            ToolOut::Done(d) => d,
            ToolOut::Deferred(_) => panic!("deferred"),
        }
    };

    run(json!({ "action": "navigate", "url": format!("http://127.0.0.1:{port}/"), "screenshot": false })).await;
    let mut read = run(json!({ "action": "read_page" })).await;
    for _ in 0..50 {
        if read.text.contains("Photo of your ID") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        read = run(json!({ "action": "read_page" })).await;
    }
    let line = read
        .text
        .lines()
        .find(|l| l.contains("Photo of your ID"))
        .unwrap_or_else(|| panic!("the frame's input is not listed:\n{}", read.text));
    assert!(line.contains("(in frame)"), "{line}");
    let photo = ref_for(&read.text, "Photo of your ID");

    let set = run(json!({ "action": "form_input", "ref": photo, "value": "id.jpg" })).await;
    assert!(!set.is_error, "{}", set.text);
    assert!(set.text.contains("is now id.jpg"), "{}", set.text);
    // The page heard it: the protocol's own `change`, in the frame.
    assert_eq!(probe(&browser, "document.title").await, "got id.jpg");

    run(json!({ "action": "close" })).await;
    server.abort();
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn two_real_browsers_clone_one_base_without_locking_or_mutating_it() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    std::fs::create_dir(&base).unwrap();
    let prefs = "user_pref(\"intl.accept_languages\", \"fr-FR\");\n";
    std::fs::write(base.join("prefs.js"), prefs).unwrap();
    let page = dir.path().join("page.html");
    std::fs::write(&page, "<input id='field'>").unwrap();
    let browser = || {
        Browser::detect()
            .expect("no firefox found; set BRUH_FIREFOX")
            .with_profile(base.clone())
            .with_shots_in(dir.path().join("shots"))
            .with_headless(true)
    };
    let a = browser();
    let b = browser();
    let navigate = json!({ "action": "navigate", "url": format!("file://{}", page.display()), "screenshot": false });
    tokio::join!(call(&a, navigate.clone()), call(&b, navigate.clone()));
    assert_eq!(probe(&a, "navigator.language").await, "fr-FR");
    assert_eq!(probe(&b, "navigator.language").await, "fr-FR");
    probe(&a, "document.getElementById('field').value = 'only a'").await;
    assert_eq!(
        probe(&b, "document.getElementById('field').value").await,
        ""
    );
    let profiles: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("bruh.pid").exists())
        .collect();
    assert_eq!(profiles.len(), 2);
    assert!(!base.join("lock").exists());
    assert!(!base.join("user.js").exists());
    assert_eq!(
        std::fs::read_to_string(base.join("prefs.js")).unwrap(),
        prefs
    );

    call(&a, json!({ "action": "close" })).await;
    assert_eq!(probe(&b, "navigator.language").await, "fr-FR");
    std::fs::write(
        base.join("prefs.js"),
        "user_pref(\"intl.accept_languages\", \"de-DE\");\n",
    )
    .unwrap();
    call(&a, navigate).await;
    assert_eq!(probe(&a, "navigator.language").await, "de-DE");
    assert_eq!(probe(&b, "navigator.language").await, "fr-FR");
    call(&a, json!({ "action": "close" })).await;
    call(&b, json!({ "action": "close" })).await;
    for _ in 0..200 {
        if profiles.iter().all(|p| !p.exists()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(profiles.iter().all(|p| !p.exists()));
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn ordinary_clicks_and_tab_commit_changes_on_blur() {
    check_blur_commits(false).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn copied_preferences_cannot_disable_blur_commits() {
    check_blur_commits(true).await;
}

async fn check_blur_commits(custom_profile: bool) {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let custom = "user_pref(\"dom.disable_window_flip\", true);\nuser_pref(\"intl.accept_languages\", \"fr-FR\");\n";
    if custom_profile {
        std::fs::create_dir(&profile).unwrap();
        std::fs::write(profile.join("user.js"), custom).unwrap();
        std::fs::write(profile.join("prefs.js"), custom).unwrap();
    }
    let browser = Browser::detect()
        .expect("no firefox found; set BRUH_FIREFOX")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    let page = dir.path().join("blur.html");
    std::fs::write(
        &page,
        r#"<!doctype html><body>
          <input aria-label="Deployment" id="deployment">
          <input aria-label="Tool" id="tool">
          <button id="outside">Outside</button>
          <a href="blur.html?second" target="_blank">Second tab</a>
          <iframe srcdoc="<input aria-label='Inside frame' id='inner'><input id='next'>"></iframe>
          <script>
            window.events = [];
            for (const kind of ['focus', 'blur', 'focusin', 'focusout']) {
              document.addEventListener(kind, e => {
                if (e.target instanceof HTMLInputElement) {
                  events.push([kind, e.target.id, e.isTrusted]);
                }
              }, true);
            }
            deployment.addEventListener('blur', () => {
              history.replaceState(null, '', '?deployment=' + deployment.value);
            });
          </script>
        </body>"#,
    )
    .unwrap();
    call(&browser, json!({ "action": "navigate", "url": format!("file://{}", page.display()), "screenshot": false })).await;
    let read = call(&browser, json!({ "action": "read_page" })).await;
    let deployment = ref_for(&read.text, "Deployment");
    let outside = ref_for(&read.text, "Outside");
    if custom_profile {
        assert_eq!(probe(&browser, "navigator.language").await, "fr-FR");
    }
    call(&browser, json!({ "action": "form_input", "ref": deployment, "value": "initial", "screenshot": false })).await;
    call(
        &browser,
        json!({ "action": "key", "keys": "Tab", "screenshot": false }),
    )
    .await;
    assert_eq!(
        probe(&browser, "location.search").await,
        "?deployment=initial"
    );
    call(
        &browser,
        json!({ "action": "form_input", "ref": deployment, "value": "", "screenshot": false }),
    )
    .await;
    call(
        &browser,
        json!({ "action": "click", "ref": outside, "screenshot": false }),
    )
    .await;
    probe(&browser, "events = []").await;
    call(
        &browser,
        json!({ "action": "click", "ref": deployment, "screenshot": false }),
    )
    .await;
    call(
        &browser,
        json!({ "action": "type", "text": "wip", "screenshot": false }),
    )
    .await;
    call(
        &browser,
        json!({ "action": "click", "ref": outside, "screenshot": false }),
    )
    .await;
    assert_eq!(
        probe(
            &browser,
            "JSON.stringify({ focused: document.hasFocus(), search: location.search, events })"
        )
        .await,
        r#"{"focused":true,"search":"?deployment=wip","events":[["focus","deployment",true],["focusin","deployment",true],["blur","deployment",true],["focusout","deployment",true]]}"#
    );
    call(
        &browser,
        json!({ "action": "form_input", "ref": deployment, "value": "main", "screenshot": false }),
    )
    .await;
    call(
        &browser,
        json!({ "action": "key", "keys": "Tab", "screenshot": false }),
    )
    .await;
    assert_eq!(probe(&browser, "location.search").await, "?deployment=main");
    assert_eq!(probe(&browser, "document.activeElement.id").await, "tool");

    let inside = ref_for(&read.text, "Inside frame");
    call(
        &browser,
        json!({ "action": "form_input", "ref": inside, "value": "frame", "screenshot": false }),
    )
    .await;
    call(
        &browser,
        json!({ "action": "key", "keys": "Tab", "screenshot": false }),
    )
    .await;
    assert_eq!(
        probe(
            &browser,
            "document.querySelector('iframe').contentDocument.activeElement.id"
        )
        .await,
        "next"
    );

    let second = ref_for(&read.text, "Second tab");
    call(
        &browser,
        json!({ "action": "click", "ref": second, "screenshot": false }),
    )
    .await;
    // A popup can select another tab behind the tool's current context.
    call(&browser, json!({ "action": "form_input", "ref": deployment, "value": "parent", "screenshot": false })).await;
    call(
        &browser,
        json!({ "action": "click", "ref": outside, "screenshot": false }),
    )
    .await;
    assert_eq!(
        probe(&browser, "location.search").await,
        "?deployment=parent"
    );
    call(
        &browser,
        json!({ "action": "tab", "index": 1, "screenshot": false }),
    )
    .await;
    assert_eq!(probe_tab(&browser, "document.hasFocus()", 1).await, "true");
    let child = call(&browser, json!({ "action": "read_page", "tab": 1 })).await;
    let deployment = ref_for(&child.text, "Deployment");
    call(
        &browser,
        json!({ "action": "form_input", "tab": 1, "ref": deployment, "value": "child", "screenshot": false }),
    )
    .await;
    call(
        &browser,
        json!({ "action": "key", "tab": 1, "keys": "Tab", "screenshot": false }),
    )
    .await;
    assert_eq!(
        probe_tab(&browser, "location.search", 1).await,
        "?deployment=child"
    );
    call(&browser, json!({ "action": "close" })).await;
    if custom_profile {
        assert_eq!(
            std::fs::read_to_string(profile.join("user.js")).unwrap(),
            custom
        );
        assert_eq!(
            std::fs::read_to_string(profile.join("prefs.js")).unwrap(),
            custom
        );
    }
}

const RENDER_PAGE: &str = r#"<!doctype html>
<title>bruh rendering fixture</title>
<div id="sized" style="width:240px;height:80px"></div>
<p id="status">waiting</p>
<button id="again" onclick="document.getElementById('status').textContent = 'clicked'">again</button>
<script>
window.renderProbe = () => new Promise(resolve => {
  let frames = 0, resizes = 0, done = false;
  const sized = document.getElementById('sized');
  const status = document.getElementById('status');
  status.textContent = 'waiting';
  const finish = () => {
    if (done) return;
    done = true;
    observer.disconnect();
    clearTimeout(timer);
    resolve(JSON.stringify({ frames, resizes }));
  };
  const check = () => {
    if (frames === 2 && resizes > 0) {
      status.textContent = 'rendered after idle';
      finish();
    }
  };
  const observer = new ResizeObserver(() => { resizes++; check(); });
  const timer = setTimeout(finish, 2500);
  observer.observe(sized);
  requestAnimationFrame(() => {
    frames++;
    requestAnimationFrame(() => { frames++; check(); });
  });
});
</script>"#;

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn rendering_callbacks_continue_after_idle_headless() {
    check_idle_rendering(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "needs a real Wayland Firefox and Sway; hides only its own test window"]
async fn rendering_callbacks_continue_on_hidden_sway_workspace() {
    assert!(std::env::var_os("SWAYSOCK").is_some(), "needs Sway");
    assert!(
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        "needs Wayland"
    );
    check_idle_rendering(true).await;
}

async fn check_idle_rendering(hidden: bool) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    std::fs::create_dir(&base).unwrap();
    // An imported/customized profile must not defeat the launch requirement.
    let custom = "user_pref(\"widget.wayland.vsync.enabled\", true);\n";
    std::fs::write(base.join("user.js"), custom).unwrap();
    let page = dir.path().join("render.html");
    std::fs::write(&page, RENDER_PAGE).unwrap();
    let browser = Browser::detect()
        .expect("no firefox found; set BRUH_FIREFOX")
        .with_profile(base.clone())
        .with_shots_in(dir.path().join("shots"))
        .with_headless(!hidden);
    call(&browser, json!({"action": "navigate", "url": format!("file://{}", page.display()), "screenshot": false})).await;

    #[cfg(target_os = "linux")]
    let desktop = if hidden {
        Some(hide_rendering_browser(dir.path()).await)
    } else {
        None
    };

    for _ in 0..2 {
        // A newly hidden window can get a final vsync tick. The regression is
        // losing *later* rendering work after the hidden window has gone idle.
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let result = probe(&browser, "renderProbe()").await;
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(result["frames"], 2, "{result}");
        assert!(result["resizes"].as_u64().unwrap() > 0, "{result}");
        let shot = call(&browser, json!({"action": "screenshot"})).await;
        assert_eq!(shot.images.len(), 1);
        assert_eq!(
            probe(&browser, "document.getElementById('status').textContent").await,
            "rendered after idle"
        );
        let read = call(&browser, json!({"action": "read_page"})).await;
        let again = ref_for(&read.text, "again");
        call(
            &browser,
            json!({"action": "click", "ref": again, "screenshot": false}),
        )
        .await;
        assert_eq!(
            probe(&browser, "document.getElementById('status').textContent").await,
            "clicked"
        );
        #[cfg(target_os = "linux")]
        if let Some((window, workspace)) = &desktop {
            let workspaces = rendering_sway(&["-t", "get_workspaces", "-r"]);
            assert!(
                workspaces.as_array().unwrap().iter().any(|w| {
                    w["name"] == *workspace && w["visible"] == false && w["focused"] == false
                }),
                "browser action exposed the test workspace"
            );
            let tree = rendering_sway(&["-t", "get_tree", "-r"]);
            let hidden = sway_rendering_node(&tree, &|n| {
                n["type"] == "workspace" && n["name"] == *workspace
            })
            .unwrap();
            let node = sway_rendering_node(&hidden, &|n| n["id"] == *window)
                .expect("browser left the hidden workspace");
            assert_ne!(node["focused"], true, "browser action took desktop focus");
        }
    }
    call(&browser, json!({"action": "close"})).await;
    assert_eq!(
        std::fs::read_to_string(base.join("user.js")).unwrap(),
        custom
    );
}

#[cfg(target_os = "linux")]
fn rendering_sway(args: &[&str]) -> Value {
    let out = std::process::Command::new("swaymsg")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "swaymsg failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[cfg(target_os = "linux")]
fn sway_rendering_node(node: &Value, predicate: &impl Fn(&Value) -> bool) -> Option<Value> {
    if predicate(node) {
        return Some(node.clone());
    }
    for field in ["nodes", "floating_nodes"] {
        if let Some(children) = node[field].as_array() {
            for child in children {
                if let Some(found) = sway_rendering_node(child, predicate) {
                    return Some(found);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn sway_rendering_focus() -> (Value, Value) {
    let workspaces = rendering_sway(&["-t", "get_workspaces", "-r"]);
    let workspace = workspaces
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["focused"] == true)
        .unwrap();
    let tree = rendering_sway(&["-t", "get_tree", "-r"]);
    let focused = sway_rendering_node(&tree, &|n| n["focused"] == true).unwrap();
    (workspace["name"].clone(), focused["id"].clone())
}

#[cfg(target_os = "linux")]
async fn hide_rendering_browser(dir: &std::path::Path) -> (Value, Value) {
    let profiles: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("bruh.pid").exists())
        .collect();
    assert_eq!(profiles.len(), 1);
    let pid: u64 = std::fs::read_to_string(profiles[0].join("bruh.pid"))
        .unwrap()
        .parse()
        .unwrap();
    let workspace = format!("__bruh_render_{}", std::process::id());
    let before = sway_rendering_focus().0;
    assert_ne!(before, workspace);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let node = loop {
        let tree = rendering_sway(&["-t", "get_tree", "-r"]);
        if let Some(node) = sway_rendering_node(&tree, &|n| n["pid"] == pid) {
            assert!(
                !node["app_id"].is_null(),
                "test requires a native Wayland window"
            );
            break node;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Firefox window not found"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let command = format!(
        "[con_id={}] move container to workspace {workspace}",
        node["id"]
    );
    let moved = rendering_sway(&["-r", &command]);
    assert!(
        moved
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["success"] == true)
    );
    let after = sway_rendering_focus();
    assert_eq!(before, after.0, "hiding the test window changed workspaces");
    assert_ne!(after.1, node["id"]);
    (node["id"].clone(), Value::String(workspace))
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn imported_session_cookie_authenticates_before_first_navigation_without_restoring_tabs() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let base = dir.path().join("base");
    std::fs::create_dir_all(source.join("sessionstore-backups")).unwrap();
    std::fs::write(source.join("prefs.js"), "// fixture").unwrap();
    let session = json!({
        "cookies": [{"host":"127.0.0.1", "name":"session_login", "value":"fixture-only", "path":"/", "httponly":true, "secure":false, "sameSite":1}],
        "windows": [{"tabs":[{"entries":[{"url":"https://must-not-restore.invalid/"}]}]}]
    });
    let mut compressed = b"mozLz40\0".to_vec();
    compressed.extend(lz4_flex::compress_prepend_size(
        &serde_json::to_vec(&session).unwrap(),
    ));
    std::fs::write(
        source.join("sessionstore-backups/recovery.jsonlz4"),
        &compressed,
    )
    .unwrap();
    bruh_browser::profiles::copy_into(&source, &base).unwrap();
    assert!(!base.join("sessionstore-backups").exists());
    assert!(!base.join("sessionstore.jsonlz4").exists());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0; 2048];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..n]);
                    assert!(request.len() < 65536);
                }
                let authenticated = String::from_utf8_lossy(&request).lines().any(|line| {
                    line.to_ascii_lowercase().starts_with("cookie:")
                        && line.contains("session_login=fixture-only")
                });
                let body = if authenticated {
                    "<title>authenticated</title>"
                } else {
                    "<title>signed out</title>"
                };
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).as_bytes()).await.unwrap();
            });
        }
    });
    let browser = Browser::detect()
        .unwrap()
        .with_profile(base.clone())
        .with_headless(true)
        .with_shots_in(dir.path().join("shots"));
    let navigate =
        json!({"action":"navigate","url":format!("http://{address}/"),"screenshot":false});
    call(&browser, navigate.clone()).await;
    assert_eq!(probe(&browser, "document.title").await, "authenticated");
    assert_eq!(
        probe(&browser, "document.cookie").await,
        "",
        "HttpOnly must survive import"
    );
    let tabs = call(&browser, json!({"action":"tabs"})).await;
    assert!(!tabs.text.contains("must-not-restore"));
    call(&browser, json!({"action":"close"})).await;
    // The sidecar is replayed into another private clone, not consumed or moved.
    call(&browser, navigate.clone()).await;
    assert_eq!(probe(&browser, "document.title").await, "authenticated");
    call(&browser, json!({"action":"close"})).await;
    // A reimport after logout must remove the old session credential.
    std::fs::remove_file(source.join("sessionstore-backups/recovery.jsonlz4")).unwrap();
    bruh_browser::profiles::copy_into(&source, &base).unwrap();
    call(&browser, navigate).await;
    assert_eq!(probe(&browser, "document.title").await, "signed out");
    call(&browser, json!({"action":"close"})).await;
    server.abort();
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn compatibility_precedes_site_scripts_headless() {
    check_compatibility_preload(true).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox and a display"]
async fn compatibility_precedes_site_scripts_headful() {
    check_compatibility_preload(false).await;
}

async fn check_compatibility_preload(headless: bool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Record in the first inline script: a late override after load is too late
    // for a site's bootstrap. A different host on loopback gives a cross-origin
    // frame without depending on the Internet or a third-party bot detector.
    const FIRST_SCRIPT: &str = r#"<script>
        const d = Object.getOwnPropertyDescriptor(Navigator.prototype, 'webdriver');
        window.first = {
            value: navigator.webdriver,
            own: Object.hasOwn(navigator, 'webdriver'),
            enumerable: d.enumerable, configurable: d.configurable,
            getter: typeof d.get, setter: typeof d.set,
            ua: navigator.userAgent,
        };
        window.frameValues = [];
        addEventListener('message', e => {
            if (e.data.kind === 'compatibility-probe')
                frameValues.push({ origin: e.origin, first: e.data.first });
        });
        if (parent !== window)
            parent.postMessage({ kind: 'compatibility-probe', first }, '*');
    </script>"#;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = format!("http://127.0.0.1:{port}");
    let cross_origin = format!("http://localhost:{port}");
    let page = format!(
        "<!doctype html><title>Compatibility fixture</title>{FIRST_SCRIPT}\
         <iframe src='/frame'></iframe><iframe src='{cross_origin}/frame'></iframe>\
         <a href='/next' target='_blank'>another tab</a>"
    );
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let page = page.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0; 2048];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..n]);
                    assert!(request.len() < 65536);
                }
                let body = if request.starts_with(b"GET /frame ") {
                    FIRST_SCRIPT
                } else {
                    &page
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    std::fs::create_dir(&base).unwrap();
    let custom = "// original base must not be modified\n";
    std::fs::write(base.join("user.js"), custom).unwrap();
    let browser = Browser::detect()
        .unwrap()
        .with_profile(base.clone())
        .with_headless(headless)
        .with_shots_in(dir.path().join("shots"));
    // Even an eval as the first action sees the initial about:blank realm prepared.
    assert_eq!(probe(&browser, "navigator.webdriver").await, "false");
    let ua = probe(&browser, "navigator.userAgent").await;
    let navigate = json!({"action":"navigate", "url":format!("{origin}/"), "screenshot":false});
    call(&browser, navigate.clone()).await;
    for action in [
        json!({"action":"reload", "screenshot":false}),
        json!({"action":"navigate", "url":format!("{origin}/next"), "screenshot":false}),
    ] {
        assert_compatibility_fixture(&browser, &ua, &origin, &cross_origin, 0).await;
        call(&browser, action).await;
    }
    assert_compatibility_fixture(&browser, &ua, &origin, &cross_origin, 0).await;
    let read = call(&browser, json!({"action":"read_page"})).await;
    call(
        &browser,
        json!({"action":"click", "ref":ref_for(&read.text, "another tab"), "screenshot":false}),
    )
    .await;
    call(
        &browser,
        json!({"action":"tab", "index":1, "screenshot":false}),
    )
    .await;
    assert_compatibility_fixture(&browser, &ua, &origin, &cross_origin, 1).await;
    call(&browser, json!({"action":"close"})).await;
    // Closing discards the preload with the session; reopening must reinstall it.
    call(&browser, navigate).await;
    assert_compatibility_fixture(&browser, &ua, &origin, &cross_origin, 0).await;
    call(&browser, json!({"action":"close"})).await;
    assert_eq!(
        std::fs::read_to_string(base.join("user.js")).unwrap(),
        custom
    );
    server.abort();
}

async fn assert_compatibility_fixture(
    browser: &Browser,
    ua: &str,
    origin: &str,
    cross_origin: &str,
    tab: usize,
) {
    for _ in 0..50 {
        if probe_tab(browser, "window.frameValues?.length", tab).await == "2" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let snapshot = probe_tab(
        browser,
        "JSON.stringify({ first, frames: frameValues })",
        tab,
    )
    .await;
    let snapshot: Value = serde_json::from_str(&snapshot).unwrap();
    let expected = json!({
        "value":false, "own":false, "enumerable":true, "configurable":true,
        "getter":"function", "setter":"undefined", "ua":ua,
    });
    assert_eq!(snapshot["first"], expected, "top-level first script");
    let frames = snapshot["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 2, "{snapshot}");
    for expected_origin in [origin, cross_origin] {
        let frame = frames
            .iter()
            .find(|f| f["origin"] == expected_origin)
            .expect("missing frame origin");
        assert_eq!(
            frame["first"], expected,
            "frame's first script at {expected_origin}"
        );
    }
}

/// The page that started this: the whole viewport is one cross-origin
/// `<iframe>`, and the top document is exactly viewport height. A wheel over it
/// has to be measured in the frame's own browsing context — measured on the
/// top document it reads "the page did not move: already at the bottom", which
/// is true of the page and says nothing about the frame under the pointer.
///
/// `127.0.0.1` and `localhost` are different hosts, so different origins,
/// without the network. The frame reports its own `scrollY` to the parent by
/// `postMessage`, so the check does not trust the code under test.
#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn a_scroll_over_a_cross_origin_frame_is_measured_in_the_frame() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const FRAME: &str = r#"<!doctype html><body style="margin:0">
        <p id="said">cross-origin-frame-marker</p>
        <div style="height:5000px"></div>
        <script>addEventListener('scroll', () => parent.postMessage({ y: scrollY }, '*'));
        addEventListener('wheel', () => parent.postMessage({ wheel: true, y: scrollY }, '*'));</script>
        </body>"#;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cross_origin = format!("http://localhost:{port}");
    let page = format!(
        "<!doctype html><title>framed</title>\
         <body style='margin:0;overflow:hidden'>\
         <script>window.frameY = 0; window.wheels = 0; addEventListener('message', e => {{ if (e.data.wheel) wheels++; else frameY = e.data.y; }});</script>\
         <iframe src='{cross_origin}/frame' style='position:fixed;inset:0;width:100%;height:100%;\
         box-sizing:border-box;border:6px solid #999;padding:4px'></iframe></body>"
    );
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let page = page.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0; 2048];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let body = if request.starts_with(b"GET /frame ") {
                    FRAME
                } else {
                    &page
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_headless(true)
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate", "url":format!("http://127.0.0.1:{port}/"), "screenshot":false}),
    )
    .await;
    // The frame has loaded when its text is readable in its own context.
    for _ in 0..50 {
        let text = call(&browser, json!({"action":"text"})).await;
        if text.text.contains("cross-origin-frame-marker") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let text = call(&browser, json!({"action":"text"})).await;
    println!("text: {}", text.text);
    assert!(
        text.text.contains(&format!(
            "[in frame {cross_origin}]\ncross-origin-frame-marker"
        )),
        "{}",
        text.text
    );

    let down = call(
        &browser,
        json!({"action":"scroll", "delta_y": 600, "screenshot": false}),
    )
    .await;
    println!("down: {}", down.text);
    let first = down.text.lines().next().unwrap();
    assert!(
        first.contains(&format!("the frame ({cross_origin})")) && first.contains("now at y="),
        "{first}"
    );
    assert!(!first.contains("the page"), "{first}");
    let mut y = String::new();
    for _ in 0..20 {
        y = probe(&browser, "window.frameY").await;
        if y != "0" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        y.parse::<f64>().unwrap() > 0.0,
        "the frame says it is at {y}"
    );
    // A real wheel reached the frame — not only a script scrolling it. A wheel
    // sent to the tab never does.
    assert_eq!(probe(&browser, "window.wheels").await, "1");
    assert!(!first.contains("directly"), "{first}");

    // All the way down, then once more: the edge reported is the frame's.
    call(
        &browser,
        json!({"action":"scroll", "delta_y": 100000, "screenshot": false}),
    )
    .await;
    let edge = call(
        &browser,
        json!({"action":"scroll", "delta_y": 500, "screenshot": false}),
    )
    .await;
    println!("edge: {}", edge.text);
    assert!(
        edge.text.lines().next().unwrap().contains(&format!(
            "the frame ({cross_origin}) did not move: already at the bottom"
        )),
        "{}",
        edge.text
    );
    call(&browser, json!({"action":"close"})).await;
    server.abort();
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn payment_fields_are_redacted_from_text_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .expect("no firefox found")
        .with_profile(dir.path().join("profile"))
        .with_headless(true);
    let page = dir.path().join("payment.html");
    std::fs::write(&page, r#"<!doctype html><body>
      <label>Card number<input autocomplete="cc-number" value="4111111111111111"></label>
      <label>Security code<input name="cvv" value="987"></label>
      <div role="textbox" aria-label="Cardholder name" contenteditable="true" autocomplete="cc-name">SECRET-CARDHOLDER</div>
      <my-payment></my-payment>
      <script>document.querySelector('my-payment').attachShadow({mode:'open'}).innerHTML =
      '<div role="textbox" contenteditable="true" autocomplete="cc-name">SECRET-SHADOW-HOLDER</div>';</script>
    </body>"#).unwrap();
    let assert_redacted = |text: &str| {
        for secret in [
            "4111111111111111",
            "987",
            "SECRET-CARDHOLDER",
            "SECRET-SHADOW-HOLDER",
            "5555555555554444",
            "123",
            "NEW-SECRET-HOLDER",
            "EXTRA-SECRET",
        ] {
            assert!(!text.contains(secret), "leaked {secret}: {text}");
        }
    };
    let navigate = call(
        &browser,
        json!({"action":"navigate", "url":format!("file://{}",page.display())}),
    )
    .await;
    assert_redacted(&navigate.text);
    let read = call(&browser, json!({"action":"read_page"})).await;
    assert_redacted(&read.text);
    let number = ref_for(&read.text, "Card number");
    let code = ref_for(&read.text, "Security code");
    let holder = ref_for(&read.text, "Cardholder name");
    let set = call(
        &browser,
        json!({"action":"form_input","ref":number,"value":"5555555555554444"}),
    )
    .await;
    assert_redacted(&set.text);
    let typed = call(&browser, json!({"action":"type","ref":code,"text":"123"})).await;
    assert_redacted(&typed.text);
    assert_redacted(
        &call(
            &browser,
            json!({"action":"form_input","ref":holder,"value":"NEW-SECRET-HOLDER"}),
        )
        .await
        .text,
    );
    assert_redacted(
        &call(
            &browser,
            json!({"action":"type","ref":holder,"text":"EXTRA-SECRET"}),
        )
        .await
        .text,
    );
    for action in ["text", "read_page", "screenshot"] {
        assert_redacted(&call(&browser, json!({"action":action})).await.text);
    }
    assert_eq!(
        probe(
            &browser,
            "document.querySelector('[autocomplete=cc-number]').value"
        )
        .await,
        "5555555555554444"
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn eval_answers_plain_json_to_the_model_and_to_code() {
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .expect("no firefox found")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"))
        .with_headless(true);
    let page = dir.path().join("values.html");
    std::fs::write(
        &page,
        "<!doctype html><title>values</title><a id=home class='nav main' href='/'>Home</a>",
    )
    .unwrap();
    call(
        &browser,
        json!({"action":"navigate", "url":format!("file://{}", page.display()), "screenshot":false}),
    )
    .await;

    let script = r#"(() => {
        const shared = {x: 1};
        const cycle = {name: 'c'}; cycle.self = cycle;
        return {
            nested: {a: {b: {c: {d: [1, 2, {e: 'deep'}]}}}},
            specials: [NaN, Infinity, -Infinity, -0, 10n ** 20n],
            missing: undefined, holes: [undefined, null],
            when: new Date(Date.UTC(2026, 6, 27, 8)),
            pattern: /a+b/gi,
            map: new Map([['k', 1], [2, 'two']]),
            set: new Set(['x', 'y']),
            node: document.getElementById('home'),
            text: document.getElementById('home').firstChild,
            doc: document,
            win: window,
            fn: () => 1,
            repeated: [shared, shared],
            cycle,
        };
    })()"#;
    let out = call(&browser, json!({"action":"eval", "script":script})).await;
    let expected = json!({
        "nested": {"a": {"b": {"c": {"d": [1, 2, {"e": "deep"}]}}}},
        "specials": ["NaN", "Infinity", "-Infinity", 0, "100000000000000000000"],
        "holes": [null, null],
        "when": "2026-07-27T08:00:00.000Z",
        "pattern": "/a+b/gi",
        "map": {"k": 1, "2": "two"},
        "set": ["x", "y"],
        "node": "[element a#home.nav.main]",
        "text": "[text \"Home\"]",
        "doc": "[document]",
        "win": "[window]",
        "fn": "[function]",
        "repeated": [{"x": 1}, {"x": 1}],
        "cycle": {"name": "c", "self": "[circular]"},
    });
    let line = out.text.lines().next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(line.strip_prefix("result: ").unwrap()).unwrap(),
        expected,
        "{}",
        out.text
    );
    let value = out.code_value(false).unwrap();
    assert_eq!(value["value"], expected, "{value}");
    assert_eq!(value["type"], "object");
    assert_eq!(value["truncated"], false);
    assert_eq!(value["title"], "values");
    assert!(
        value["url"].as_str().unwrap().ends_with("values.html"),
        "{value}"
    );

    // Strings read as themselves; a promise is awaited.
    let out = call(
        &browser,
        json!({"action":"eval", "script":"Promise.resolve('Ready\\u00a0now')"}),
    )
    .await;
    assert_eq!(out.text.lines().next(), Some("result: Ready\u{a0}now"));

    // The model glances at 4,000 bytes; code gets the whole string.
    let out = call(
        &browser,
        json!({"action":"eval", "script":"JSON.stringify(Array.from({length: 2000}, (_, i) => ({i})))"}),
    )
    .await;
    assert!(out.text.contains("[truncated: "), "{}", out.text);
    let value = out.code_value(false).unwrap();
    let rows: Vec<Value> = serde_json::from_str(value["value"].as_str().unwrap()).unwrap();
    assert_eq!(
        (rows.len(), value["truncated"].clone()),
        (2000, json!(false))
    );

    // Past the limit for code, it says so instead of handing over a fragment.
    let out = call(
        &browser,
        json!({"action":"eval", "script":"'y'.repeat(600000)"}),
    )
    .await;
    let value = out.code_value(false).unwrap();
    assert_eq!(value["truncated"], true);
    assert_eq!(value["value"].as_str().unwrap().len(), 512 * 1024 - 2);
    assert!(
        value["note"].as_str().unwrap().contains("over the"),
        "{value}"
    );

    // Deeper than the serialization depth is marked, not silently dropped.
    let out = call(
        &browser,
        json!({"action":"eval", "script":"(() => { const root = {}; let at = root; for (let i = 0; i < 40; i++) at = at.next = {}; return root; })()"}),
    )
    .await;
    let value = out.code_value(false).unwrap();
    assert_eq!(value["truncated"], true, "{value}");
    assert!(
        value["note"].as_str().unwrap().contains("nested deeper"),
        "{value}"
    );
    assert!(value["value"].to_string().contains("[object]"), "{value}");
    assert!(
        out.text.contains("[nested deeper than 32 levels"),
        "{}",
        out.text
    );
    call(&browser, json!({"action":"close"})).await;
}
