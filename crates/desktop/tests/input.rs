#![cfg(unix)]
//! Clicking, checked by something that is not us.
//!
//! `#[ignore]`d twice over: it needs a real compositor, and it opens a window
//! and moves the pointer on somebody's desktop.
//!
//! ```text
//! cargo test -p bruh-desktop --test input -- --ignored --nocapture
//! ```
//!
//! The design is the point. A test that clicks and then asks the *desktop* tool
//! whether the click was right would be asking the accused. So it drives a real
//! Firefox through `bruh-browser`, clicks it through `bruh-desktop`, and asks
//! the **page** where the click landed. Three independent things have to agree:
//! sway's idea of the window's rectangle, `grim`'s idea of the same rectangle,
//! and the browser's idea of where its own viewport is on screen.
//!
//! That chain — image pixel → logical screen point → application → the event
//! the application received — is the whole claim of the input half, and it is
//! not something to assume.

use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use bruh_desktop::Desktop;
use serde_json::json;

const PAGE: &str = r#"<!doctype html><meta charset=utf-8><title>bruh input probe</title>
<style>
 html,body{margin:0;height:100%;background:#111;color:#eee;font:24px monospace}
 #all{position:fixed;inset:0;display:flex;align-items:center;justify-content:center;background:#0a5}
</style>
<div id=all>click anywhere</div>
<script>
  // Every event, not just the ones on a target: an action that lands somewhere
  // unexpected has to report where, or a failure says only "nothing happened".
  window.landed = null;
  window.clicks = 0;
  window.dblclicks = 0;
  window.drag = { down: null, moves: 0, up: null };
  window.wheel = { count: 0, dy: 0, dx: 0 };
  const at = e => ({ x: Math.round(e.clientX), y: Math.round(e.clientY) });
  addEventListener('dblclick', () => { window.dblclicks++ }, true);
  addEventListener('click', e => {
    window.clicks++;
    window.landed = at(e);
    document.getElementById('all').textContent =
      'landed ' + window.landed.x + ',' + window.landed.y + ' of ' + innerWidth + 'x' + innerHeight;
  }, true);
  addEventListener('mousedown', e => { window.drag = { down: at(e), moves: 0, up: null } }, true);
  addEventListener('mousemove', e => { if (window.drag.down && !window.drag.up) window.drag.moves++ }, true);
  addEventListener('mouseup', e => { window.drag.up = at(e) }, true);
  addEventListener('wheel', e => {
    window.wheel.count++;
    window.wheel.dy += Math.sign(e.deltaY);
    window.wheel.dx += Math.sign(e.deltaX);
  }, true);
</script>
"#;

fn ctx() -> ToolCtx {
    ToolCtx {
        cwd: std::path::PathBuf::from("."),
    }
}

async fn ok(tool: &dyn Tool, args: serde_json::Value) -> Done {
    match tool.run(args.clone(), &ctx()).await {
        ToolOut::Done(d) => {
            assert!(!d.is_error, "{args} failed:\n{}", d.text);
            d
        }
        ToolOut::Deferred(_) => panic!("deferred"),
    }
}

async fn failed(tool: &dyn Tool, args: serde_json::Value) -> Done {
    match tool.run(args.clone(), &ctx()).await {
        ToolOut::Done(d) => {
            assert!(d.is_error, "{args} unexpectedly succeeded:\n{}", d.text);
            d
        }
        ToolOut::Deferred(_) => panic!("deferred"),
    }
}

/// Ask the page something, through the browser tool.
async fn probe(browser: &Browser, script: &str) -> String {
    let out = ok(browser, json!({ "action": "eval", "script": script })).await;
    out.text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("result: "))
        .unwrap_or_default()
        .to_string()
}

/// The logical size a mapping line reports, falling back to the image size for
/// the 1:1 form where they are the same thing.
fn logical_size(text: &str, iw: f64, ih: f64) -> (i32, i32) {
    let line = text.lines().find(|l| l.starts_with("image ")).unwrap();
    match line.split(" covers logical ").nth(1) {
        Some(rest) => {
            let spec = rest.split_whitespace().next().unwrap();
            let (w, h) = spec.split_once('x').unwrap();
            (w.parse().unwrap(), h.parse().unwrap())
        }
        None => (iw as i32, ih as i32),
    }
}

/// The mapping a capture reported, as the model would read it: the image size
/// and the factor from image pixels to logical ones.
fn read_mapping(text: &str) -> (f64, f64, i32, i32) {
    let line = text
        .lines()
        .find(|l| l.starts_with("image "))
        .unwrap_or_else(|| panic!("no mapping line in:\n{text}"));
    let size = line.split_whitespace().nth(1).unwrap();
    let (w, h) = size.split_once('x').unwrap();
    let (w, h): (f64, f64) = (w.parse().unwrap(), h.parse().unwrap());
    // "… at X,Y — image x F + (X, Y) = screen", or the 1:1 form with no factor.
    let origin = line
        .split(" at ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or("0,0");
    let (ox, oy) = origin.split_once(',').unwrap_or(("0", "0"));
    (
        w,
        h,
        ox.trim().parse().unwrap_or(0),
        oy.trim().parse().unwrap_or(0),
    )
}

#[tokio::test]
#[ignore = "needs a real sway session, and opens a window on it"]
async fn a_click_lands_where_the_page_says_it_should() {
    let Some(desktop) = Desktop::detect().await else {
        panic!("no desktop backend: needs a sway session with grim");
    };
    let Some(browser) = Browser::detect() else {
        panic!("no firefox to use as the oracle");
    };
    let dir = tempfile::tempdir().unwrap();
    let desktop = desktop.with_shots_in(dir.path().join("shots"));
    let page = dir.path().join("probe.html");
    std::fs::write(&page, PAGE).unwrap();

    // Headful on purpose: an invisible window has no place on a screen, and a
    // place on a screen is the entire subject.
    let browser = browser
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("browser-shots"))
        .with_headless(false);
    ok(
        &browser,
        json!({ "action": "navigate", "url": format!("file://{}", page.display()), "screenshot": false }),
    )
    .await;

    // NOT from the browser. A Wayland client is not told where it is on screen —
    // `mozInnerScreenX` came back as 660 for a window sway puts at x=2400 — so
    // the application can never be the source of geometry. Only the compositor
    // knows, which is why every coordinate in this tool comes from it.
    //
    // So the test needs no absolute position from the page at all: the button is
    // centred in the viewport, the viewport is centred in the window, and the
    // window is what was captured. Click the middle of the image and the button
    // is what is there.
    let windows = ok(&desktop, json!({ "action": "windows" })).await;
    let line = windows
        .text
        .lines()
        .find(|l| l.contains("bruh input probe"))
        .unwrap_or_else(|| panic!("the probe window is not listed:\n{}", windows.text));
    let id: i64 = line.split_whitespace().next().unwrap().parse().unwrap();

    // Captured, clicked twice, and read back — with a retry, because this runs
    // on a desktop someone else is using. A window that moves between the
    // capture and the click is refused by design ("capture it again"), so the
    // test does exactly what it tells a model to do rather than assuming the
    // desktop holds still.
    let mut attempt = 0;
    let (seen, iw, ih, fx, fy, ax, ay, dx, dy) = loop {
        attempt += 1;
        assert!(
            attempt <= 4,
            "the window would not hold still for four attempts"
        );

        let shot = ok(
            &desktop,
            json!({ "action": "capture", "window": id.to_string() }),
        )
        .await;
        let (iw, ih, _, _) = read_mapping(&shot.text);
        let (logical_w, logical_h) = logical_size(&shot.text, iw, ih);
        let (fx, fy) = (f64::from(logical_w) / iw, f64::from(logical_h) / ih);
        // Derived from the image, not hardcoded: where a new window opens and
        // how big it is depends on the layout at the time, and a test that
        // needs a particular window size is a test that fails when someone
        // moves a window.
        let (dx, dy) = ((iw / 4.0).round().min(200.0), (ih / 4.0).round().min(120.0));
        assert!(
            dx >= 20.0 && dy >= 20.0,
            "the window is {iw}x{ih}, too small to measure a factor in"
        );
        let (ax, ay) = ((iw / 2.0).round() as i64, (ih / 2.0).round() as i64);
        let (bx, by) = (ax + dx as i64, ay + dy as i64);

        let mut got = Vec::new();
        let mut moved_under_us = false;
        for (ix, iy) in [(ax, ay), (bx, by)] {
            match desktop
                .run(
                    json!({ "action": "click", "window": id.to_string(), "x": ix, "y": iy }),
                    &ctx(),
                )
                .await
            {
                ToolOut::Done(d) if d.is_error && d.text.contains("moved or resized") => {
                    eprintln!("the window moved mid-measurement; capturing again");
                    moved_under_us = true;
                    break;
                }
                ToolOut::Done(d) => {
                    assert!(!d.is_error, "{}", d.text);
                    eprintln!("{}", d.text.lines().next().unwrap_or(""));
                }
                ToolOut::Deferred(_) => panic!("deferred"),
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let landed = probe(&browser, "JSON.stringify(window.landed)").await;
            assert_ne!(
                landed, "null",
                "the page never saw the click at image ({ix}, {iy}) — the chain from image pixel \
                 to application is broken"
            );
            let at: serde_json::Value = serde_json::from_str(&landed).expect(&landed);
            got.push((at["x"].as_f64().unwrap(), at["y"].as_f64().unwrap()));
            ok(
                &browser,
                json!({ "action": "eval", "script": "window.landed = null" }),
            )
            .await;
        }
        if moved_under_us {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            continue;
        }
        break (got, iw, ih, fx, fy, ax, ay, dx, dy);
    };

    let want = (dx * fx, dy * fy);
    let moved = (seen[1].0 - seen[0].0, seen[1].1 - seen[0].1);
    eprintln!(
        "moved {dx},{dy} in a {iw}x{ih} image (factor {fx:.3},{fy:.3}); the page saw the click \
         move {:.0},{:.0}, expected {:.0},{:.0}",
        moved.0, moved.1, want.0, want.1
    );
    // A proportional bound, not a pixel one. What this catches is a *scale*
    // error — a wrong factor, or none applied — which shows up as tens of
    // pixels or a wrong ratio.
    let slack = (want.0.abs() * 0.06 + 4.0, want.1.abs() * 0.06 + 4.0);
    assert!(
        (moved.0 - want.0).abs() <= slack.0 && (moved.1 - want.1).abs() <= slack.1,
        "the stated factor is not the real one: {moved:?} where the mapping implies {want:?}"
    );

    let offset = (seen[0].0 - ax as f64 * fx, seen[0].1 - ay as f64 * fy);
    eprintln!(
        "the two coordinate spaces differ by {:.0},{:.0}",
        offset.0, offset.1
    );
    assert!(
        offset.0.abs() <= 40.0 && offset.1 <= 10.0 && offset.1 >= -250.0,
        "the origin is off by {offset:?}, which is not a window border and some chrome"
    );

    // The vendor spellings, against the same oracle. The parser has unit tests;
    // this is the part they cannot prove — that a call written the way
    // Anthropic's computer tool writes it reaches the actual pixel, all the way
    // through the coordinate conversion and out to the application.
    ok(
        &browser,
        json!({ "action": "eval", "script": "window.landed = null; window.clicks = 0" }),
    )
    .await;
    let shot = ok(
        &desktop,
        json!({ "action": "screenshot", "window": id.to_string() }),
    )
    .await;
    assert!(shot.text.contains("logical"), "{}", shot.text);
    match desktop
        .run(
            json!({ "action": "left_click", "window": id.to_string(),
                    "coordinate": [ax, ay] }),
            &ctx(),
        )
        .await
    {
        ToolOut::Done(d) if d.is_error && d.text.contains("moved or resized") => {
            eprintln!("the window moved before the vendor-spelling check; skipping it");
        }
        ToolOut::Done(d) => {
            assert!(!d.is_error, "{}", d.text);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let landed = probe(&browser, "JSON.stringify(window.landed)").await;
            assert_ne!(
                landed, "null",
                "`left_click` with `coordinate` never reached the page — the vendor spelling is                  advertised but does not work"
            );
            let at: serde_json::Value = serde_json::from_str(&landed).expect(&landed);
            let (got_x, got_y) = (at["x"].as_f64().unwrap(), at["y"].as_f64().unwrap());
            // The same point the canonical spelling hit, within a pixel of
            // rounding — it is literally the same code path underneath.
            assert!(
                (got_x - seen[0].0).abs() <= 2.0 && (got_y - seen[0].1).abs() <= 2.0,
                "`left_click`+`coordinate` landed at ({got_x}, {got_y}) but `click`+x/y landed                  at {:?}",
                seen[0]
            );

            // And a double click is two, not one.
            ok(
                &browser,
                json!({ "action": "eval", "script": "window.clicks = 0" }),
            )
            .await;
            ok(
                &desktop,
                json!({ "action": "double_click", "window": id.to_string(),
                        "coordinate": [ax, ay] }),
            )
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let clicks = probe(&browser, "String(window.clicks)").await;
            let doubles = probe(&browser, "String(window.dblclicks)").await;
            assert_eq!(clicks, "2", "double_click sent {clicks} clicks");
            eprintln!(
                "the vendor spellings work: `left_click`+`coordinate` landed at \
                 ({got_x}, {got_y}), `double_click` produced {clicks} clicks and {doubles} \
                 double click"
            );
            assert_eq!(
                doubles, "1",
                "the two clicks were not close enough together for the page to call it a double                  click, which is the only thing double_click is for"
            );
        }
        ToolOut::Deferred(_) => panic!("deferred"),
    }

    // `wait` needs no desktop at all, and should not pretend to.
    let waited = ok(&desktop, json!({ "action": "wait", "duration": 0.2 })).await;
    assert!(waited.text.contains("0.2s"), "{}", waited.text);

    // Where the pointer is: sway's IPC lists pointer devices and no
    // coordinates, so this is a refusal here and works on X11. Either way it
    // must not invent a position.
    let pos = desktop
        .run(json!({ "action": "cursor_position" }), &ctx())
        .await;
    match pos {
        ToolOut::Done(d) if d.is_error => {
            assert!(
                d.text.contains("does not report where the pointer is"),
                "{}",
                d.text
            );
        }
        ToolOut::Done(d) => panic!("sway reported a pointer position: {}", d.text),
        ToolOut::Deferred(_) => panic!("deferred"),
    }

    // A drag, which this backend cannot do — and says so rather than sending a
    // press and a release at one point and calling it a drag. The measurement
    // behind that refusal: sway delivers no synthetic movement inside the
    // pointer grab a held button creates.
    let no_drag = failed(
        &desktop,
        json!({ "action": "drag", "window": id.to_string(),
                "x": ax, "y": ay, "to_x": ax + dx as i64, "to_y": ay + dy as i64 }),
    )
    .await;
    assert!(no_drag.text.contains("pointer grab"), "{}", no_drag.text);
    assert!(no_drag.text.contains("virtual pointer"), "{}", no_drag.text);

    // Scrolling, in the direction asked for.
    ok(
        &browser,
        json!({ "action": "eval", "script": "window.wheel = { count: 0, dy: 0, dx: 0 }" }),
    )
    .await;
    ok(
        &desktop,
        json!({ "action": "scroll", "window": id.to_string(), "x": ax, "y": ay,
                "direction": "down", "amount": 3 }),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let wheeled = probe(&browser, "JSON.stringify(window.wheel)").await;
    let w: serde_json::Value = serde_json::from_str(&wheeled).expect(&wheeled);
    eprintln!("the page saw the wheel as {w}");
    assert!(
        w["count"].as_u64().unwrap_or(0) >= 1,
        "no wheel event arrived: {w}"
    );
    assert!(
        w["dy"].as_i64().unwrap_or(0) > 0,
        "scrolled down and the page saw {w}"
    );

    // A zoom: a part of the window at full size, and the coordinate space it
    // hands back is its own. Captured again first, so the region is in a
    // mapping that describes the window as it is now — scrolling a page does not
    // move a window, but a test that assumes nothing is a test that keeps
    // working.
    let fresh = ok(
        &desktop,
        json!({ "action": "capture", "window": id.to_string() }),
    )
    .await;
    eprintln!(
        "before zooming: {}",
        fresh.text.lines().nth(1).unwrap_or("")
    );
    let (fw, fh, _, _) = read_mapping(&fresh.text);
    let (zax, zay) = ((fw / 2.0).round() as i64, (fh / 2.0).round() as i64);
    let (zdx, zdy) = ((fw / 5.0).round() as i64, (fh / 5.0).round() as i64);
    let zoomed = ok(
        &desktop,
        json!({ "action": "zoom", "window": id.to_string(),
                "region": [zax - zdx, zay - zdy, zax + zdx, zay + zdy] }),
    )
    .await;
    assert_eq!(zoomed.images.len(), 1, "{}", zoomed.text);
    assert!(
        zoomed.text.contains("x/y now refer to THIS image"),
        "{}",
        zoomed.text
    );
    let (zw, zh, _, _) = read_mapping(&zoomed.text);
    // 200x120 image pixels of a 1.091 mapping is about 218x131 logical, and a
    // zoom is captured at full size — so the image is bigger than the region
    // asked for in image pixels, which is the entire point of zooming.
    let asked = (2 * zdx, 2 * zdy);
    eprintln!(
        "the zoom came back {zw}x{zh} for a {}x{} region of the image",
        asked.0, asked.1
    );
    assert!(
        zw >= asked.0 as f64 && zh >= asked.1 as f64,
        "a zoom of a downscaled image should not be smaller than the region asked for: \
         {zw}x{zh} for {asked:?}"
    );

    // And clicking in the zoom's own space lands where the zoom says.
    ok(
        &browser,
        json!({ "action": "eval", "script": "window.landed = null" }),
    )
    .await;
    ok(
        &desktop,
        json!({ "action": "click", "window": id.to_string(),
                "x": (zw / 2.0).round() as i64, "y": (zh / 2.0).round() as i64 }),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let after_zoom = probe(&browser, "JSON.stringify(window.landed)").await;
    assert_ne!(
        after_zoom, "null",
        "a click in the zoom's space never arrived"
    );
    let z: serde_json::Value = serde_json::from_str(&after_zoom).expect(&after_zoom);
    // The centre of the zoomed region is the point it was centred on.
    let (zx, zy) = (z["x"].as_f64().unwrap(), z["y"].as_f64().unwrap());
    // The centre of the zoomed region is the point it was centred on, which is
    // the centre of the window — the same place the first click landed.
    assert!(
        (zx - seen[0].0).abs() <= 12.0 && (zy - seen[0].1).abs() <= 12.0,
        "the centre of the zoom is not where the region was centred: ({zx}, {zy}) against {:?}",
        seen[0]
    );

    // An unchanged desktop is described rather than photographed again.
    let again = ok(
        &desktop,
        json!({ "action": "capture", "window": id.to_string() }),
    )
    .await;
    let once_more = ok(
        &desktop,
        json!({ "action": "capture", "window": id.to_string() }),
    )
    .await;
    assert!(
        !again.images.is_empty(),
        "the first capture after a zoom has to be sent: {}",
        again.text
    );
    assert!(
        once_more.images.is_empty() && once_more.text.contains("unchanged"),
        "the same pixels were sent twice: {}",
        once_more.text
    );

    // The refusals, on a window that really exists.
    let outside = failed(
        &desktop,
        json!({ "action": "click", "window": id.to_string(), "x": iw as i64 + 50, "y": ay }),
    )
    .await;
    assert!(outside.text.contains("outside"), "{}", outside.text);

    let both = failed(
        &desktop,
        json!({ "action": "click", "window": id.to_string(), "x": 1, "y": 1, "screen_x": 1, "screen_y": 1 }),
    )
    .await;
    assert!(both.text.contains("or"), "{}", both.text);

    ok(&browser, json!({ "action": "close" })).await;
}
