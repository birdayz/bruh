//! The live viewer against a real Firefox (RFC 0026): native WebRTC into a
//! second Firefox standing in for the web viewer, JPEG frames, takeover, and
//! the page recorder's account of what the human did.
//!
//! `#[ignore]`d like `tests/firefox.rs`. Nothing leaves the machine: the
//! pages are files, or a site served over loopback HTTP from 127.0.0.1.
//!
//! ```text
//! cargo test -p bruh-browser --test live_firefox -- --ignored --nocapture
//! ```

use std::sync::Arc;
use std::time::{Duration, Instant};

use bruh_browser::live::{Activity, Input, Pointer};
use bruh_browser::{Browser, BrowserCatalog, LiveBrowser};
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};

const PAGE: &str = r#"<!doctype html>
<html><head><title>live page</title><style>
  body { margin: 0; font: 16px sans-serif; background: #047857; color: white; }
  #go { position: absolute; left: 100px; top: 100px; width: 200px; height: 60px; }
  #name { position: absolute; left: 100px; top: 200px; width: 300px; height: 30px; }
  #entry { position: absolute; left: 100px; top: 260px; width: 300px; height: 30px; }
  #tall { height: 4000px; }
</style></head>
<body>
  <button id="go" onclick="document.title = 'clicked'">Apply coupon</button>
  <input id="name" aria-label="Promo code">
  <input id="entry" type="password" aria-label="Entry">
  <button id="show" style="position: absolute; left: 420px; top: 260px; width: 80px; height: 30px"
    onclick="document.getElementById('entry').type = 'text'">Show</button>
  <input id="login" autocomplete="current-password" aria-label="Login"
    style="position: absolute; left: 100px; top: 320px; width: 300px; height: 30px">
  <input id="f4" name="user_pin" aria-label="Number"
    style="position: absolute; left: 100px; top: 380px; width: 300px; height: 30px">
  <input id="early" type="password" aria-label="Early"
    style="position: absolute; left: 100px; top: 440px; width: 300px; height: 30px">
  <button style="position: absolute; left: 420px; top: 440px; width: 80px; height: 30px"
    onclick="document.getElementById('early').type = 'text'">Show</button>
  <button style="position: absolute; left: 420px; top: 500px; width: 80px; height: 30px"
    onclick="document.getElementById('later').type = 'text'">Show</button>
  <div id="state">untouched</div>
  <div id="tall"></div>
  <div id="blink" style="position: fixed; left: 900px; top: 500px; width: 200px; height: 200px; background: #ff0000"></div>
  <script>
    // A password field the page adds once it has loaded.
    setTimeout(() => {
      const later = document.createElement('input');
      later.id = 'later';
      later.type = 'password';
      later.setAttribute('aria-label', 'Later');
      later.style = 'position: absolute; left: 100px; top: 500px; width: 300px; height: 30px';
      document.body.append(later);
    }, 300);
    // Something that keeps changing while this tab is in the background, to
    // tell a live capture of a background tab from one stale frame.
    let lit = false;
    setInterval(() => {
      if (!document.hidden) return;
      lit = !lit;
      document.getElementById('blink').style.background = lit ? '#ffff00' : '#ff0000';
    }, 150);
  </script>
</body></html>
"#;

const BLUE: &str =
    "<!doctype html><title>blue page</title><body style='margin:0;background:#1d4ed8'></body>";

/// Wait until the viewer's video shows roughly `rgb` at `(x, y)`.
async fn pixel_becomes(viewer: &Browser, (x, y): (u32, u32), rgb: [i64; 3]) -> Vec<i64> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let raw = eval(
            viewer,
            &format!(
                r#"(() => {{ const v = window.__video; const c = document.createElement("canvas");
                c.width = v.videoWidth || 1; c.height = v.videoHeight || 1;
                c.getContext("2d").drawImage(v, 0, 0);
                return JSON.stringify([...c.getContext("2d").getImageData({x}, {y}, 1, 1).data]); }})()"#
            ),
        )
        .await;
        let px: Vec<i64> = serde_json::from_str(&raw).unwrap();
        // Firefox 159's encoder delivers pure red as about (255, 26, 1).
        if (0..3).all(|i| (px[i] - rgb[i]).abs() < 32) {
            return px;
        }
        assert!(
            Instant::now() < deadline,
            "the video never showed {rgb:?}; last {px:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn ctx() -> ToolCtx {
    ToolCtx {
        cwd: std::path::PathBuf::from("."),
    }
}

async fn run(b: &Browser, args: Value) -> Done {
    match b.run(args, &ctx()).await {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("a browser action deferred"),
    }
}

async fn eval(b: &Browser, script: &str) -> String {
    let out = run(b, json!({ "action": "eval", "script": script })).await;
    assert!(!out.is_error, "eval failed: {}", out.text);
    out.text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("result: "))
        .unwrap_or_default()
        .to_string()
}

const AGENT_BROWSER: &str = "agent";

fn profile_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    dir.join(format!("{name}-profile"))
}

fn browser(dir: &std::path::Path, name: &str) -> Browser {
    Browser::detect()
        .expect("no firefox found; set BRUH_FIREFOX")
        .with_profile(profile_path(dir, name))
        .with_shots_in(dir.join(format!("{name}-shots")))
        .with_viewport(1280, 800)
        .with_headless(true)
}

async fn until<F: std::future::Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The agent's browser, watchable as `bruh web` registers the root's.
fn watched(dir: &std::path::Path) -> (Arc<Browser>, BrowserCatalog, LiveBrowser) {
    let catalog = BrowserCatalog::new();
    let agent = Arc::new(browser(dir, AGENT_BROWSER).with_catalog(catalog.clone()));
    catalog.register("root", &agent);
    let live = catalog.get("root").expect("registered");
    (agent, catalog, live)
}

/// The same, the agent's page at `url`, and the human in control.
async fn taken_at(dir: &std::path::Path, url: &str) -> (Arc<Browser>, BrowserCatalog, LiveBrowser) {
    let (agent, catalog, live) = watched(dir);
    let out = run(&agent, json!({ "action": "navigate", "url": url })).await;
    assert!(!out.is_error, "{}", out.text);
    live.take_control().await.unwrap();
    (agent, catalog, live)
}

/// A human's click at `(x, y)`: the pointer moves there, presses, releases.
fn click(x: f64, y: f64) -> Vec<Input> {
    [Pointer::Move, Pointer::Down, Pointer::Up]
        .into_iter()
        .map(|kind| Input::Pointer {
            kind,
            x,
            y,
            button: 0,
        })
        .collect()
}

/// Wait until at least `n` steps are recorded.
async fn steps_at_least(live: &LiveBrowser, n: usize) {
    until(&format!("{n} steps"), || async {
        live.status().await.recorded_steps >= n
    })
    .await;
}

/// The steps so far, put back as they were. Only on a current-thread
/// runtime: there nothing is recorded between the taking and the putting
/// back, which would come after the steps put back and merge with none.
async fn peek(catalog: &BrowserCatalog) -> Option<Activity> {
    let activity = catalog.take_activity("root").await?;
    catalog.restore_activity(activity.clone());
    Some(activity)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real Firefox"]
async fn a_human_watches_takes_over_and_hands_back_a_repro() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("page.html");
    std::fs::write(&page, PAGE).unwrap();
    let viewer_page = dir.path().join("viewer.html");
    std::fs::write(
        &viewer_page,
        "<!doctype html><title>viewer</title><body></body>",
    )
    .unwrap();

    let (agent, catalog, live) = watched(dir.path());

    // Watching never launches anything.
    let status = live.status().await;
    assert!(!status.running && status.tabs.is_empty(), "{status:?}");
    assert!(live.frame(None, 80, None).await.is_err());

    let out = run(
        &agent,
        json!({ "action": "navigate", "url": format!("file://{}", page.display()) }),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let status = live.status().await;
    assert!(status.running, "{status:?}");
    assert!(status.webrtc, "chrome context unavailable: {status:?}");
    assert_eq!(status.tabs.len(), 1);
    assert_eq!(status.tabs[0].title, "live page");
    let tab = status.active_tab.clone().unwrap();

    // Frames: JPEG, the viewport's size, and an unchanged page costs nothing.
    let started = Instant::now();
    let frame = live.frame(None, 80, None).await.unwrap().expect("a frame");
    eprintln!(
        "first frame in {:?}, {} bytes",
        started.elapsed(),
        frame.jpeg.len()
    );
    assert_eq!(&frame.jpeg[..2], &[0xFF, 0xD8]);
    assert_eq!((frame.width, frame.height), (1280, 800));
    assert!(
        live.frame(None, 80, Some(&frame.etag))
            .await
            .unwrap()
            .is_none()
    );
    let shots = dir.path().join("agent-shots");
    let before = std::fs::read_dir(&shots).map(|d| d.count()).unwrap_or(0);

    // Native WebRTC into a second Firefox, as the web viewer would receive it.
    let viewer = browser(dir.path(), "viewer");
    let out = run(
        &viewer,
        json!({ "action": "navigate", "url": format!("file://{}", viewer_page.display()) }),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let (stream, offer) = live.start_stream(None).await.expect("an offer");
    assert!(offer.contains("m=video"), "{offer}");
    // Real addresses a viewer on another machine can reach, not only mDNS
    // names it cannot resolve: Firefox does not obfuscate this peer's.
    assert!(
        offer
            .lines()
            .any(|l| l.starts_with("a=candidate") && !l.contains(".local")),
        "only mDNS candidates: {offer}"
    );
    let answer = eval(
        &viewer,
        &format!(
            r#"(async () => {{
                const video = document.createElement("video");
                video.muted = true; video.playsInline = true; video.autoplay = true;
                document.body.appendChild(video);
                const pc = new RTCPeerConnection({{ iceServers: [] }});
                window.__pc = pc; window.__video = video;
                pc.ontrack = e => {{ video.srcObject = e.streams[0] || new MediaStream([e.track]); video.play().catch(() => {{}}); }};
                await pc.setRemoteDescription({{ type: "offer", sdp: {offer} }});
                await pc.setLocalDescription(await pc.createAnswer());
                await new Promise(r => {{
                    if (pc.iceGatheringState === "complete") return r();
                    pc.addEventListener("icegatheringstatechange", () => pc.iceGatheringState === "complete" && r());
                    setTimeout(r, 2500);
                }});
                return JSON.stringify(pc.localDescription.sdp);
            }})()"#,
            offer = serde_json::to_string(&offer).unwrap()
        ),
    )
    .await;
    let answer: String = serde_json::from_str(&answer).expect(&answer);
    live.answer_stream(&stream, &answer)
        .await
        .expect("answered");
    let pixel = eval(
        &viewer,
        r#"(async () => {
            const v = window.__video;
            const start = performance.now();
            while (performance.now() - start < 8000 && !(v.videoWidth > 0 && v.currentTime > 0.2))
                await new Promise(r => setTimeout(r, 50));
            const c = document.createElement("canvas");
            c.width = v.videoWidth || 1; c.height = v.videoHeight || 1;
            c.getContext("2d").drawImage(v, 0, 0);
            return JSON.stringify({ state: window.__pc.connectionState, w: v.videoWidth, h: v.videoHeight,
                px: [...c.getContext("2d").getImageData(600, 600, 1, 1).data],
                ms: Math.round(performance.now() - start) });
        })()"#,
    )
    .await;
    eprintln!("viewer: {pixel}");
    let seen: Value = serde_json::from_str(&pixel).unwrap();
    assert_eq!(seen["state"], "connected", "{seen}");
    assert_eq!(
        (seen["w"].as_u64(), seen["h"].as_u64()),
        (Some(1280), Some(800)),
        "{seen}"
    );
    // #047857 is (4, 120, 87); video coding may move it a little.
    let px: Vec<i64> = serde_json::from_value(seen["px"].clone()).unwrap();
    assert!(
        (px[0] - 4).abs() < 20 && (px[1] - 120).abs() < 20 && (px[2] - 87).abs() < 20,
        "{px:?}"
    );

    // The privileged stream offers real addresses; a page in the same Firefox
    // still sees only mDNS names, so browsing reveals no LAN address.
    let gathered = eval(
        &agent,
        r#"(async () => {
            const pc = new RTCPeerConnection({ iceServers: [] });
            pc.createDataChannel("probe");
            await pc.setLocalDescription(await pc.createOffer());
            await new Promise(r => {
                if (pc.iceGatheringState === "complete") return r();
                pc.addEventListener("icegatheringstatechange", () => pc.iceGatheringState === "complete" && r());
                setTimeout(r, 3000);
            });
            const hosts = pc.localDescription.sdp.split("\r\n")
                .filter(l => l.startsWith("a=candidate") && l.includes(" typ host"))
                .map(l => l.split(" ")[4]);
            pc.close();
            return JSON.stringify(hosts);
        })()"#,
    )
    .await;
    let hosts: Vec<String> = serde_json::from_str(&gathered).expect(&gathered);
    assert!(!hosts.is_empty(), "the page gathered no host candidates");
    assert!(
        hosts.iter().all(|h| h.ends_with(".local")),
        "a page saw real host addresses: {hosts:?}"
    );

    // Take control: the agent is refused, the human's input lands.
    live.take_control().await.unwrap();
    assert!(live.status().await.human);
    let refused = run(&agent, json!({ "action": "screenshot" })).await;
    assert!(
        refused.is_error && refused.text.contains("taken control"),
        "{}",
        refused.text
    );

    live.input(Some(&tab), click(200.0, 130.0)).await.unwrap();
    live.input(Some(&tab), click(250.0, 215.0)).await.unwrap();
    live.input(Some(&tab), vec![Input::Text("SAVE20".into())])
        .await
        .unwrap();
    live.input(Some(&tab), click(250.0, 275.0)).await.unwrap();
    live.input(Some(&tab), vec![Input::Text("hunter2".into())])
        .await
        .unwrap();
    // "Show password" makes it a text field; it is still a password.
    live.input(Some(&tab), click(460.0, 275.0)).await.unwrap();
    live.input(Some(&tab), click(250.0, 275.0)).await.unwrap();
    live.input(Some(&tab), vec![Input::Text("9".into())])
        .await
        .unwrap();
    // A text field that says it holds a password is one.
    live.input(Some(&tab), click(250.0, 335.0)).await.unwrap();
    live.input(Some(&tab), vec![Input::Text("letmein".into())])
        .await
        .unwrap();
    // So is one whose name says PIN in a programmer's words.
    live.input(Some(&tab), click(250.0, 395.0)).await.unwrap();
    live.input(Some(&tab), vec![Input::Text("4321".into())])
        .await
        .unwrap();
    // Revealed before anyone focused it, with a name that says nothing.
    live.input(Some(&tab), click(460.0, 455.0)).await.unwrap();
    live.input(Some(&tab), click(250.0, 455.0)).await.unwrap();
    live.input(Some(&tab), vec![Input::Text("swordfish".into())])
        .await
        .unwrap();
    // Added by the page after it loaded, then revealed before its first focus.
    live.input(Some(&tab), click(460.0, 515.0)).await.unwrap();
    live.input(Some(&tab), click(250.0, 515.0)).await.unwrap();
    live.input(Some(&tab), vec![Input::Text("opensesame".into())])
        .await
        .unwrap();
    live.input(Some(&tab), click(250.0, 275.0)).await.unwrap();
    live.input(
        Some(&tab),
        vec![
            Input::Key {
                down: true,
                key: "Enter".into(),
            },
            Input::Key {
                down: false,
                key: "Enter".into(),
            },
        ],
    )
    .await
    .unwrap();
    live.input(
        Some(&tab),
        vec![Input::Wheel {
            x: 600.0,
            y: 400.0,
            delta_x: 0.0,
            delta_y: 900.0,
        }],
    )
    .await
    .unwrap();
    live.mark("the total should change here", None)
        .await
        .unwrap();
    // The scroll is reported once the page comes to rest, after the mark: the
    // twenty-second step, after the twenty of the input above and the mark.
    until("the scroll step", || {
        let live = live.clone();
        async move { live.status().await.recorded_steps >= 22 }
    })
    .await;
    // The typing changed the pixels, so the frame's etag did too.
    assert!(
        live.frame(None, 80, Some(&frame.etag))
            .await
            .unwrap()
            .is_some(),
        "an etag that never changes would say nothing changed"
    );

    // A tab of its own, shown on the same stream; then the first tab, now in
    // the background, which must still be captured live.
    let blue = dir.path().join("blue.html");
    std::fs::write(&blue, BLUE).unwrap();
    live.input(
        None,
        vec![Input::NewTab(Some(format!("file://{}", blue.display())))],
    )
    .await
    .unwrap();
    until("a second tab", || {
        let live = live.clone();
        async move {
            live.status()
                .await
                .tabs
                .iter()
                .any(|t| t.title == "blue page")
        }
    })
    .await;
    let status = live.status().await;
    let second = status.active_tab.clone().unwrap();
    assert_ne!(second, tab, "the new tab is the active one");
    live.switch_stream(&stream, &second).await.unwrap();
    let px = pixel_becomes(&viewer, (600, 600), [29, 78, 216]).await;
    eprintln!("switched to the new tab: {px:?}");
    live.switch_stream(&stream, &tab).await.unwrap();
    let px = pixel_becomes(&viewer, (600, 300), [4, 120, 87]).await;
    eprintln!("the background tab: {px:?}");
    // Live, not one stale frame: its blinking square keeps changing.
    pixel_becomes(&viewer, (1000, 600), [255, 0, 0]).await;
    pixel_becomes(&viewer, (1000, 600), [255, 255, 0]).await;
    pixel_becomes(&viewer, (1000, 600), [255, 0, 0]).await;
    let frame = live.frame(Some(&tab), 80, None).await.unwrap().unwrap();
    assert_eq!((frame.width, frame.height), (1280, 800));

    live.release_control().await.unwrap();
    let activity = catalog.take_activity("root").await.expect("activity");
    let summaries: Vec<&str> = activity.steps.iter().map(|s| s.summary.as_str()).collect();
    eprintln!("{summaries:#?}");
    let joined = summaries.join("\n");
    assert!(
        joined.contains("Clicked button \"Apply coupon\""),
        "{joined}"
    );
    assert!(
        joined.contains("Typed \"SAVE20\" into textbox \"Promo code\""),
        "{joined}"
    );
    assert!(joined.contains("sensitive, not recorded"), "{joined}");
    for secret in [
        "hunter2",
        "hunter29",
        "letmein",
        "4321",
        "swordfish",
        "opensesame",
    ] {
        assert!(!joined.contains(secret), "{secret} leaked: {joined}");
        assert!(
            !serde_json::to_string(&activity).unwrap().contains(secret),
            "{secret} leaked into the details"
        );
    }
    assert!(joined.contains("Typed into textbox \"Login\""), "{joined}");
    assert!(joined.contains("Typed into textbox \"Number\""), "{joined}");
    // Revealed, with a name that says nothing: remembered as a password.
    assert!(
        joined.contains("Typed into textbox \"Entry\" (8 characters, sensitive"),
        "{joined}"
    );
    // Revealed before their first focus, one added late: still passwords.
    for (field, length) in [("Early", 9), ("Later", 10)] {
        assert!(
            joined.contains(&format!(
                "Typed into textbox \"{field}\" ({length} characters, sensitive"
            )),
            "{joined}"
        );
    }
    assert!(joined.contains("Pressed Enter"), "{joined}");
    // A new tab arrives at its page, not at the blank one it opens as.
    let opened = activity
        .steps
        .iter()
        .find(|s| s.kind == "new_tab")
        .expect("the new tab");
    assert!(
        opened.details["arrived"]
            .as_str()
            .is_some_and(|url| url.ends_with("/blue.html")),
        "{opened:?}"
    );
    assert!(joined.contains("Scrolled the page"), "{joined}");
    assert!(
        joined.contains("Marked this moment: the total should change here"),
        "{joined}"
    );
    let block = activity.prompt_block();
    assert!(!block.contains("hunter2"));
    let (body, summary) = bruh_browser::live::split_activity(&format!("look{block}"));
    assert_eq!(body, "look");
    assert_eq!(summary.unwrap().total, activity.total());
    assert!(
        catalog.take_activity("root").await.is_none(),
        "handed over twice"
    );

    // Viewing wrote nothing; the one mark wrote one keyframe.
    let after = std::fs::read_dir(&shots).map(|d| d.count()).unwrap_or(0);
    assert_eq!(after, before + 1);

    // Control returned: the agent drives again, and sees the page afresh.
    let out = run(
        &agent,
        json!({ "action": "eval", "script": "document.title" }),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("clicked"), "{}", out.text);

    live.stop_stream(&stream).await.unwrap();
}

/// Back and forward through pages of the human's own: each says where it
/// arrived, and the page gone back to is heard. Firefox's back-forward cache
/// would restore it with no load and with its recorder silent, so a watchable
/// browser launches without one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real Firefox"]
async fn back_and_forward_say_where_they_arrived_and_the_page_gone_back_to_is_heard() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.html");
    let b = dir.path().join("b.html");
    std::fs::write(
        &a,
        format!(
            r#"<!doctype html><title>A</title>
            <a href="file://{}" style="position:absolute;left:10px;top:10px;font-size:40px">to b</a>
            <button style="position:absolute;left:10px;top:200px;width:200px;height:60px">On A</button>"#,
            b.display()
        ),
    )
    .unwrap();
    std::fs::write(
        &b,
        r#"<!doctype html><title>B</title>
        <button style="position:absolute;left:10px;top:200px;width:200px;height:60px">On B</button>"#,
    )
    .unwrap();

    let (_agent, catalog, live) = taken_at(dir.path(), &format!("file://{}", a.display())).await;

    let on = |title: &'static str| {
        let live = live.clone();
        async move {
            until(&format!("page {title}"), || {
                let live = live.clone();
                async move { live.status().await.tabs.iter().any(|t| t.title == title) }
            })
            .await;
        }
    };
    live.input(None, click(40.0, 30.0)).await.unwrap();
    on("B").await;
    live.input(None, click(60.0, 220.0)).await.unwrap();
    steps_at_least(&live, 3).await;
    live.input(None, vec![Input::Back]).await.unwrap();
    on("A").await;
    live.input(None, click(60.0, 220.0)).await.unwrap();
    steps_at_least(&live, 5).await;
    live.input(None, vec![Input::Forward]).await.unwrap();
    on("B").await;
    // A click once B has loaded: its report follows B's load, so once it is
    // in, the load that says where forward arrived has been seen.
    live.input(None, click(60.0, 220.0)).await.unwrap();
    steps_at_least(&live, 7).await;
    live.release_control().await.unwrap();

    let activity = catalog.take_activity("root").await.expect("activity");
    let summaries: Vec<&str> = activity.steps.iter().map(|s| s.summary.as_str()).collect();
    eprintln!("{summaries:#?}");
    let at = |kind: &str| {
        activity
            .steps
            .iter()
            .position(|s| s.kind == kind)
            .unwrap_or_else(|| panic!("no {kind} step: {summaries:?}"))
    };
    let (back, forward) = (at("back"), at("forward"));
    let arrived = |step: usize| {
        activity.steps[step].details["arrived"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    assert!(arrived(back).ends_with("/a.html"), "{summaries:?}");
    assert!(arrived(forward).ends_with("/b.html"), "{summaries:?}");
    let on_a = summaries
        .iter()
        .position(|s| *s == "Clicked button \"On A\"")
        .unwrap_or_else(|| panic!("the page gone back to was not heard: {summaries:?}"));
    assert!(back < on_a && on_a < forward, "{summaries:?}");
}

// The page and the API run on different loopback ports. A simple POST does
// not need a preflight: the server can hear it even when the page cannot read back.
const FEEDBACK: &str = r#"<!doctype html><title>Feedback</title>
<style>form{position:absolute;left:8px;top:8px}button{display:block;width:180px;height:40px;margin-bottom:24px}</style>
<form><button value="saved">Save note</button><button value="paused">Save while paused</button></form>
<script>document.forms[0].onsubmit = async e => {
    e.preventDefault();
    const url = new URL("/feedback-" + e.submitter.value, location.origin);
    url.port = location.hash.slice(1);
    url.searchParams.set("example", "fixture-only-" + "x".repeat(200));
    try { const r = await fetch(url, {method:"POST"}); document.title = "read " + r.status; }
    catch { document.title = "unreadable"; }
};</script>"#;

struct Site {
    port: u16,
    heard: Arc<std::sync::Mutex<Vec<String>>>,
    stop: std::sync::mpsc::Sender<()>,
    server: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        // Wake the blocking accept so the server can see the stop signal.
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// A site over loopback HTTP, shaped like the one user testing found these
/// on. `/a` has an image that takes five seconds (so `load` comes late, or
/// never), a link to `/redir` (a 302 to `/b`), a search form to `/b`, a
/// beacon on the way out, a fetch to a closed port and a POST the server
/// resets; `/b` settles its address to `/b-final`. The beacon is reset too,
/// once it has arrived. Returns the port, and every request the site heard.
fn site() -> Site {
    use std::io::{Read, Write};
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let a = format!(
        r#"<!doctype html><title>A</title><img src="/slow.png">
        <a href="/redir" style="font-size:40px;position:absolute;left:10px;top:10px">to b</a>
        <form action="/b" style="position:absolute;left:10px;top:120px">
          <input name=q style="width:200px;height:30px"><button>Go</button></form>
        <script>addEventListener("pagehide", () => navigator.sendBeacon("/beacon", "x"))</script>
        <script>fetch("http://127.0.0.1:{closed}/api").catch(() => {{}})</script>
        <script>fetch("/order", {{ method: "POST", body: "x" }}).catch(() => {{}})</script>"#
    );
    let b = r#"<!doctype html><title>B</title><script>history.replaceState(null, "", "/b-final")</script>b"#;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = heard.clone();
    let (stop, stopped) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stopped.try_recv().is_ok() {
                break;
            }
            let (Ok(mut stream), a, log) = (stream, a.clone(), log.clone()) else {
                continue;
            };
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head);
                let target = head.split_whitespace().nth(1).unwrap_or("/");
                let path = target.split('?').next().unwrap_or("/");
                let method = head.split_whitespace().next().unwrap_or_default();
                log.lock().unwrap().push(format!("{method} {path}"));
                // Closed with the body unread: reset.
                if matches!(path, "/beacon" | "/order") {
                    return;
                }
                if path.starts_with("/slow") {
                    std::thread::sleep(Duration::from_secs(5));
                }
                let (status, extra, body) = match path {
                    "/feedback" => (
                        "200 OK",
                        "content-type: text/html\r\n",
                        FEEDBACK.to_string(),
                    ),
                    "/feedback-saved" => (
                        "200 OK",
                        "access-control-allow-origin: *\r\n",
                        String::new(),
                    ),
                    "/feedback-paused" => ("503 Service Unavailable", "", String::new()),
                    "/redir" => ("302 Found", "location: /b\r\n", String::new()),
                    "/a" => ("200 OK", "content-type: text/html\r\n", a),
                    "/b" => ("200 OK", "content-type: text/html\r\n", b.to_string()),
                    _ => ("200 OK", "content-type: text/plain\r\n", "x".to_string()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    Site {
        port,
        heard,
        stop,
        server: Some(server),
    }
}

/// The handback records both form submissions. Whether the page can read the
/// reply and what HTTP status Firefox reports are separate facts.
#[tokio::test]
#[ignore = "needs a real Firefox with English (en-US) available"]
async fn a_cross_origin_form_reports_what_firefox_said_about_the_reply() {
    let dir = tempfile::tempdir().unwrap();
    let profile = profile_path(dir.path(), AGENT_BROWSER);
    std::fs::create_dir(&profile).unwrap();
    std::fs::write(
        profile.join("prefs.js"),
        "user_pref(\"intl.locale.requested\", \"en-US\");\n",
    )
    .unwrap();
    let page = site();
    let api = site();
    let url = format!("http://127.0.0.1:{}/feedback#{}", page.port, api.port);
    let (agent, catalog, live) = watched(dir.path());
    let out = run(&agent, json!({ "action": "navigate", "url": url })).await;
    assert!(!out.is_error, "{}", out.text);
    // What Firefox says about a reply is console output, heard only once the
    // console is recorded.
    let out = run(&agent, json!({ "action": "console" })).await;
    assert!(!out.is_error, "{}", out.text);
    live.take_control().await.unwrap();
    for (y, outcome) in [(25.0, "read 200"), (88.0, "unreadable")] {
        live.input(None, click(45.0, y)).await.unwrap();
        until(outcome, || async {
            live.status()
                .await
                .tabs
                .iter()
                .any(|tab| tab.title == outcome)
        })
        .await;
    }
    let posts: Vec<_> = api
        .heard
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.starts_with("POST "))
        .cloned()
        .collect();
    assert_eq!(posts, ["POST /feedback-saved", "POST /feedback-paused"]);
    until(
        "both handback submits and Firefox's cross-origin error",
        || async {
            peek(&catalog).await.is_some_and(|a| {
                a.steps.iter().filter(|s| s.kind == "submit").count() >= 2
                    && a.steps.iter().any(|s| {
                        s.kind == "console" && s.summary.contains("Cross-Origin Request Blocked")
                    })
            })
        },
    )
    .await;
    live.release_control().await.unwrap();
    let activity = catalog.take_activity("root").await.unwrap();
    assert_eq!(
        activity.steps.iter().filter(|s| s.kind == "submit").count(),
        2
    );
    let notice = activity
        .steps
        .iter()
        .find(|s| s.kind == "console" && s.summary.contains("Cross-Origin Request Blocked"))
        .unwrap();
    assert!(
        notice.summary.contains("reported HTTP 503"),
        "lost the reported status: {}",
        notice.summary
    );
    assert!(
        notice.summary.contains("Access-Control-Allow-Origin"),
        "{}",
        notice.summary
    );
    assert!(
        !notice.summary.contains("fixture-only"),
        "echoed the request query"
    );
}

/// What a human did on a real site, told as they would tell it: a request
/// abandoned on the way out or a beacon is not a failure, a request the page
/// waited for is, a POST too; a redirect and a settling address are one
/// arrival; back arrives when the page commits, not when its slow image lets
/// it load; and Enter in a form is one key and one submit, not also a click.
///
/// On one thread, so the trace can be looked at while the human holds
/// control ([`peek`]).
#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn a_real_sites_traffic_is_told_as_the_human_would_tell_it() {
    let dir = tempfile::tempdir().unwrap();
    let site = site();
    let url = format!("http://127.0.0.1:{}/a", site.port);
    let (_agent, catalog, live) = taken_at(dir.path(), &url).await;

    let at = |path: &'static str| {
        let live = live.clone();
        async move {
            until(&format!("the tab at {path}"), || {
                let live = live.clone();
                async move {
                    live.status()
                        .await
                        .tabs
                        .first()
                        .is_some_and(|t| t.url.ends_with(path))
                }
            })
            .await;
        }
    };
    let steps = async || live.status().await.recorded_steps;

    // The page's own fetch fails once it has run: it is listening again.
    live.input(None, vec![Input::Reload]).await.unwrap();
    steps_at_least(&live, 2).await;
    live.input(None, click(40.0, 30.0)).await.unwrap();
    at("/b-final").await;
    let before = steps().await;
    live.input(None, vec![Input::Back]).await.unwrap();
    at("/a").await;
    steps_at_least(&live, before + 2).await;
    let before = steps().await;
    live.input(None, click(60.0, 135.0)).await.unwrap();
    live.input(None, vec![Input::Text("shoes".into())])
        .await
        .unwrap();
    live.input(
        None,
        vec![
            Input::Key {
                down: true,
                key: "Enter".into(),
            },
            Input::Key {
                down: false,
                key: "Enter".into(),
            },
        ],
    )
    .await
    .unwrap();
    at("/b-final").await;
    // The click, the typing, the Enter, the submit and where it went.
    steps_at_least(&live, before + 5).await;
    // The settled address follows the arrival by moments.
    until("the settled address", || async {
        peek(&catalog).await.is_some_and(|activity| {
            activity.steps.last().is_some_and(|step| {
                step.kind == "navigation"
                    && step.details["url"]
                        .as_str()
                        .is_some_and(|url| url.ends_with("/b-final"))
            })
        })
    })
    .await;
    live.release_control().await.unwrap();

    let activity = catalog.take_activity("root").await.expect("activity");
    let summaries: Vec<&str> = activity.steps.iter().map(|s| s.summary.as_str()).collect();
    eprintln!("{summaries:#?}");
    let joined = summaries.join("\n");
    // Abandoned, and sent on the way out: both were asked for, neither told.
    let heard = site.heard.lock().unwrap().clone();
    assert!(heard.iter().any(|r| r == "GET /slow.png"), "{heard:?}");
    assert!(heard.iter().any(|r| r == "POST /beacon"), "{heard:?}");
    assert!(!joined.contains("NS_BINDING_ABORTED"), "{joined}");
    assert!(!joined.contains("/beacon"), "{joined}");
    for (method, path) in [("GET", "/api"), ("POST", "/order")] {
        assert!(
            summaries
                .iter()
                .any(|s| s.starts_with(&format!("Request failed: {method}")) && s.contains(path)),
            "the page's failed {method} {path} went untold: {joined}"
        );
    }
    // What the human did and where it took them, without the page's noise.
    let told: Vec<&bruh_browser::live::Step> = activity
        .steps
        .iter()
        .filter(|s| !matches!(s.kind.as_str(), "network" | "console"))
        .collect();
    let kinds: Vec<&str> = told.iter().map(|s| s.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "reload",
            "click",
            "navigation",
            "back",
            "click",
            "input",
            "key",
            "submit",
            "navigation"
        ],
        "{joined}"
    );
    let detail = |step: &bruh_browser::live::Step, name: &str| {
        step.details[name].as_str().unwrap_or_default().to_string()
    };
    assert!(detail(told[0], "arrived").ends_with("/a"), "{joined}");
    assert_eq!(told[1].summary, "Clicked link \"to b\"");
    assert!(detail(told[2], "url").ends_with("/b-final"), "{joined}");
    // Back arrived when /a committed, seconds before its image let it load.
    assert!(detail(told[3], "arrived").ends_with("/a"), "{joined}");
    assert_eq!(told[6].summary, "Pressed Enter in textbox \"q\"");
    assert!(detail(told[8], "url").ends_with("/b-final"), "{joined}");
}

/// After a click the viewer learns whether it left focus somewhere to type,
/// following it into a same-origin frame and an open shadow root; a field
/// that takes no typing, or one a phone opens a picker for, is nowhere to.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real Firefox"]
async fn a_click_says_whether_it_left_somewhere_to_type() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("focus.html");
    std::fs::write(
        &page,
        r#"<!doctype html><title>focus</title><style>body { margin: 0 }</style>
        <input aria-label="Text" style="position:absolute;left:10px;top:10px;width:200px;height:30px">
        <button style="position:absolute;left:10px;top:60px;width:200px;height:30px">Button</button>
        <input type=checkbox style="position:absolute;left:10px;top:110px;width:30px;height:30px">
        <div contenteditable style="position:absolute;left:10px;top:160px;width:200px;height:30px">edit</div>
        <iframe srcdoc="<body style='margin:0'><input style='width:200px;height:30px'></body>"
          style="position:absolute;left:300px;top:10px;width:300px;height:100px;border:0"></iframe>
        <div id=host style="position:absolute;left:10px;top:210px;width:200px;height:30px"></div>
        <input readonly value=fixed style="position:absolute;left:10px;top:260px;width:200px;height:30px">
        <input disabled style="position:absolute;left:10px;top:310px;width:200px;height:30px">
        <input type=date style="position:absolute;left:10px;top:360px;width:200px;height:30px">
        <input onfocus="this.disabled = true"
          style="position:absolute;left:10px;top:410px;width:200px;height:30px">
        <script>
          document.getElementById("host").attachShadow({ mode: "open" }).innerHTML =
            "<input style='margin:0;border:0;width:200px;height:30px'>";
        </script>"#,
    )
    .unwrap();
    let (_agent, _catalog, live) =
        taken_at(dir.path(), &format!("file://{}", page.display())).await;
    for (what, (x, y), editable) in [
        ("a text field", (100.0, 25.0), true),
        // Focus does not move to it, and the field it was in loses it.
        (
            "a disabled field, after a text field",
            (100.0, 325.0),
            false,
        ),
        ("a button", (100.0, 75.0), false),
        ("a checkbox", (25.0, 125.0), false),
        ("an editor", (100.0, 175.0), true),
        ("a field in a shadow root", (100.0, 225.0), true),
        ("a readonly field", (100.0, 275.0), false),
        ("a date", (100.0, 375.0), false),
        // Firefox moves focus off it soon after, not always before the
        // question: `el.disabled` is pinned in `tests/recorder_js.rs`.
        ("a field disabled once focused", (100.0, 425.0), false),
        ("a field in a frame", (400.0, 25.0), true),
    ] {
        assert_eq!(
            live.input(None, click(x, y)).await.unwrap(),
            Some(editable),
            "{what}"
        );
    }
    assert_eq!(
        live.input(None, vec![Input::Text("x".into())])
            .await
            .unwrap(),
        None
    );
}

/// Two sites over loopback HTTP: `127.0.0.1` serves `/top`, which embeds
/// `/frame` from `localhost` — another site, so Firefox runs the frame in a
/// process of its own, as a payment provider's button is run. The frame's
/// button opens `/popup` in a new window the way such a button does, whose
/// own button closes it again; anything typed into the frame's field becomes
/// the top page's title. Returns the port.
fn two_sites() -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let top = format!(
        r#"<!doctype html><title>shop</title><body style="margin:0">
        <iframe src="http://localhost:{port}/frame"
          style="position:absolute;left:100px;top:100px;width:400px;height:200px;border:0"></iframe>
        <script>addEventListener("message", (e) => {{ document.title = "typed " + e.data; }})</script>"#
    );
    let frame = r#"<!doctype html><body style="margin:0">
        <button style="position:absolute;left:0;top:0;width:200px;height:60px"
          onclick="window.open('/popup', 'pay', 'width=450,height=600')">Pay</button>
        <input style="position:absolute;left:0;top:100px;width:200px;height:30px"
          oninput="parent.postMessage(this.value, '*')">"#;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (Ok(mut stream), top) = (stream, top.clone()) else {
                continue;
            };
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head);
                let body = match head.split_whitespace().nth(1).unwrap_or("/") {
                    "/top" => top,
                    "/frame" => frame.to_string(),
                    "/tall" => format!(r#"<!doctype html><body style="margin:0">
                        <iframe src="http://localhost:{port}/form" style="border:0;width:900px;height:1800px"></iframe>
                        <script>
                          addEventListener('message', e => document.title = e.data);
                          addEventListener('scroll', () => {{ if (scrollY !== 900) document.title = 'page ' + scrollY; }});
                        </script>"#),
                    "/form" => r#"<!doctype html><body style="margin:0">
                        <div style="position:absolute;left:100px;top:950px;width:200px;height:100px"
                          onwheel="event.preventDefault(); parent.postMessage('cancelled', '*')"></div>
                        <div style="position:absolute;left:100px;top:1550px;width:200px;height:100px;overflow:auto;overscroll-behavior:contain"
                          onwheel="parent.postMessage('contained', '*')"><div style="height:400px"></div></div>
                        <input style="position:absolute;left:100px;top:1180px;width:200px;height:40px"
                          oninput="parent.postMessage(this.value, '*')">
                        <div style="position:absolute;left:100px;top:1300px;width:200px;height:200px;overflow:auto"
                          onscroll="parent.postMessage(this.scrollTop > 0 ? 'down' : 'up', '*')">
                          <div style="height:900px"></div></div>"#.to_string(),
                    "/popup" => r#"<!doctype html><title>pay here</title><body style="margin:0">
                        <button style="width:400px;height:300px" onclick="window.close()">Done</button>"#
                        .to_string(),
                    _ => String::new(),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    port
}

/// The tab is already scrolled down a tall, cross-site form. Its input at
/// y=1200 appears at y=300, below the tab's height in frame coordinates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real Firefox"]
async fn scrolled_frame_accepts_clicks_text_and_wheel_in_both_directions() {
    let dir = tempfile::tempdir().unwrap();
    let port = two_sites();
    let (agent, _catalog, live) = watched(dir.path());
    let out = run(
        &agent,
        json!({
            "action": "navigate", "url": format!("http://127.0.0.1:{port}/tall"),
            "fresh_profile": true, "headless": true, "screenshot": false,
        }),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    // Navigation can return while the child is still loading. Wait for it,
    // not for a successful click: the very first click must land.
    until("the form to load", || async {
        eval(&agent, "document.readyState").await == "complete"
    })
    .await;
    assert_eq!(eval(&agent, "scrollTo(0, 900); scrollY").await, "900");
    live.take_control().await.unwrap();
    let title = async |expected: &str| {
        until(expected, || async {
            live.status().await.tabs.iter().any(|t| t.title == expected)
        })
        .await;
    };
    // A busy viewer can send the first keystroke with the click that focuses the field.
    let mut events = click(150.0, 300.0);
    events.extend([true, false].map(|down| Input::Key {
        down,
        key: "e".into(),
    }));
    assert_eq!(live.input(None, events).await.unwrap(), Some(true));
    live.input(None, vec![Input::Text("xample".into())])
        .await
        .unwrap();
    title("example").await;
    let wheel = async |y, delta_y| {
        live.input(
            None,
            vec![Input::Wheel {
                x: 150.0,
                y,
                delta_x: 0.0,
                delta_y,
            }],
        )
        .await
        .unwrap();
    };
    wheel(500.0, 120.0).await;
    title("down").await;
    wheel(500.0, -240.0).await;
    title("up").await;
    wheel(100.0, -120.0).await;
    title("cancelled").await;
    wheel(700.0, -120.0).await;
    title("contained").await;
    // Neither the list nor the two guarded regions moved the outer page.
    // One unused wheel over the form should move it exactly once.
    wheel(200.0, -120.0).await;
    title("page 780").await;
    // The form moved up in its own coordinates; avoid the cancel region.
    wheel(380.0, 120.0).await;
    live.release_control().await.unwrap();
    assert_eq!(eval(&agent, "scrollY").await, "900");
}

/// A human's click and typing reach into a frame from another site, as a
/// person's would: sent to the tab, Firefox delivers them to the `<iframe>`
/// element and the button inside never hears them. The window that button
/// opens is shown to the human, as a browser would bring it forward.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real Firefox"]
async fn a_human_reaches_into_a_frame_from_another_site_and_sees_the_window_it_opens() {
    let dir = tempfile::tempdir().unwrap();
    let port = two_sites();
    let (_agent, _catalog, live) =
        taken_at(dir.path(), &format!("http://127.0.0.1:{port}/top")).await;
    let shop = live.status().await.active_tab.unwrap();
    // The frame has loaded once it can be typed into.
    until("the frame to load", || async {
        live.input(None, click(150.0, 215.0)).await.unwrap() == Some(true)
    })
    .await;
    live.input(None, vec![Input::Text("4111".into())])
        .await
        .unwrap();
    until("the typing to reach the frame", || async {
        live.status()
            .await
            .tabs
            .iter()
            .any(|t| t.title == "typed 4111")
    })
    .await;

    live.input(None, click(150.0, 130.0)).await.unwrap();
    until("the window the button opened to be shown", || async {
        let status = live.status().await;
        status.tabs.len() == 2 && status.active_tab.as_deref() != Some(shop.as_str())
    })
    .await;
    let status = live.status().await;
    let shown = status.active_tab.clone().unwrap();
    let popup = status.tabs.iter().find(|t| t.id == shown).unwrap();
    assert!(popup.url.ends_with("/popup"), "{status:?}");
    // At the session's viewport, so what the human sees is where they click.
    let frame = live.frame(None, 80, None).await.unwrap().unwrap();
    assert_eq!((frame.width, frame.height), (1280, 800));

    // Closed by the page, the human is back where they were.
    live.input(None, click(200.0, 150.0)).await.unwrap();
    until("the shop to be shown again", || async {
        live.status().await.active_tab.as_deref() == Some(shop.as_str())
    })
    .await;
}

/// An ordinary-named field (like `name="login"` or `name="token"` in a frame)
/// into which the agent injected a secret handle is also marked in the
/// recorder's own sandbox, so later human takeover edits redact its value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real Firefox"]
async fn injected_secret_in_ordinary_field_is_redacted_on_later_human_takeover() {
    use bruh_secrets::{ApprovalDecision, ListFilter, MemoryVault, SecretBroker, VaultHub};

    let dir = tempfile::tempdir().unwrap();
    let page_html = r#"<!doctype html><title>login</title><body style="margin:0">
        <input id="login" name="login" aria-label="Login"
          style="position:absolute;left:20px;top:20px;width:240px;height:30px">
        <iframe src="/frame"
          style="position:absolute;left:20px;top:80px;width:280px;height:60px;border:0"></iframe>
        <button id="done" style="position:absolute;left:20px;top:160px;width:100px;height:30px">Done</button>
        </body>"#;
    let frame_html = r#"<!doctype html><body style="margin:0">
        <input id="tok" name="token" aria-label="Token"
          style="width:240px;height:30px">
        </body>"#;

    let vault = Arc::new(MemoryVault::new("bw"));
    vault.insert_login(
        "app",
        "App",
        ["http://127.0.0.1"],
        "alice-secret-user",
        "pw-secret",
        Some("123456"),
    );
    let hub = Arc::new(VaultHub::new());
    hub.register(vault);
    let broker = Arc::new(SecretBroker::new(hub));
    let listed = broker.list(None, &ListFilter::default()).await.unwrap();
    let user_handle = listed.items[0].fields["username"].clone();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => head.push(byte[0]),
                    _ => break,
                }
            }
            let head = String::from_utf8_lossy(&head);
            let body = match head.split_whitespace().nth(1).unwrap_or("/") {
                "/frame" => frame_html,
                _ => page_html,
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });

    let catalog = BrowserCatalog::new();
    let agent = Arc::new(
        browser(dir.path(), "agent")
            .with_catalog(catalog.clone())
            .with_secrets(broker.clone()),
    );
    catalog.register("root", &agent);
    let live = catalog.get("root").expect("registered");

    let nav = run(
        &agent,
        json!({ "action": "navigate", "url": format!("http://127.0.0.1:{port}/"), "screenshot": false }),
    )
    .await;
    assert!(!nav.is_error, "{}", nav.text);
    let read = run(&agent, json!({ "action": "read_page" })).await;
    assert!(!read.is_error, "{}", read.text);

    // Find refs for both the top-page `Login` field and the iframe's `Token` field.
    let ref_of = |label: &str| {
        read.text
            .lines()
            .find(|l| l.contains(label))
            .and_then(|l| l.split('[').nth(1))
            .and_then(|s| s.split(']').next())
            .unwrap_or_else(|| panic!("no ref for {label} in:\n{}", read.text))
            .to_string()
    };
    let login_ref = ref_of("Login");
    let token_ref = ref_of("Token");

    for (r, h) in [(login_ref, user_handle.clone()), (token_ref, user_handle)] {
        let b = Arc::clone(&agent);
        let mut call = tokio::spawn(async move {
            run(
                &b,
                json!({ "action": "form_input", "ref": r, "value": h, "screenshot": false }),
            )
            .await
        });
        let mut rx = broker.subscribe();
        let done = loop {
            if let Some(req) = broker.pending_requests().into_iter().next() {
                broker
                    .resolve_request(&req.id, ApprovalDecision::ApproveOnce)
                    .unwrap();
                break call.await.unwrap();
            }
            tokio::select! {
                res = &mut call => break res.unwrap(),
                changed = rx.changed() => {
                    changed.unwrap();
                }
            }
        };
        assert!(!done.is_error, "{}", done.text);
    }

    // Human takes control and appends text to both fields.
    live.take_control().await.unwrap();
    for (x, y, extra) in [(120.0, 35.0, "-human1"), (120.0, 95.0, "-human2")] {
        live.input(None, click(x, y)).await.unwrap();
        live.input(None, vec![Input::Text(extra.into())])
            .await
            .unwrap();
        // Blur by clicking the Done button so the debounced input flushes immediately.
        live.input(None, click(50.0, 175.0)).await.unwrap();
    }

    until("both human edits to be recorded", || async {
        peek(&catalog).await.is_some_and(|activity| {
            activity.steps.iter().filter(|s| s.kind == "input").count() >= 2
        })
    })
    .await;
    live.release_control().await.unwrap();

    let activity = catalog.take_activity("root").await.expect("activity");
    let inputs: Vec<_> = activity
        .steps
        .iter()
        .filter(|s| s.kind == "input")
        .collect();
    assert!(
        inputs.iter().any(|s| s.summary.contains("\"Login\"")),
        "{inputs:#?}"
    );
    assert!(
        inputs.iter().any(|s| s.summary.contains("\"Token\"")),
        "{inputs:#?}"
    );
    for step in &inputs {
        assert_eq!(step.details["sensitive"], json!(true), "{step:#?}");
    }
    let block = activity.prompt_block();
    assert!(!block.contains("alice-secret-user"), "{block}");
    assert!(!block.contains("-human1"), "{block}");
    assert!(!block.contains("-human2"), "{block}");
    assert!(block.contains("sensitive"), "{block}");
}

/// A click lands where the human sees it when the page is not the size the
/// viewer was told. Firefox can take room from a page under the viewer's
/// eyes (a bar of its own above the page), as a window a page opened can
/// resize itself: the viewer is shown the page as it is (its video, or a
/// frame, has the page's own size) while the coordinates it sends are in the
/// viewport status gives. Sent unmapped, a click on a field near the bottom
/// lands lower down, on the help text under it (a payment form's expiry date
/// and its "the format is mm / yy"), and the field never gets focus.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real Firefox"]
async fn a_click_lands_where_the_human_sees_it_on_a_page_not_the_size_told() {
    let dir = tempfile::tempdir().unwrap();
    let pay = dir.path().join("pay.html");
    std::fs::write(
        &pay,
        r#"<!doctype html><title>pay</title><style>body { margin: 0 }</style>
        <input id="expiry" aria-label="Expiry date" aria-describedby="expiry-helper-msg"
          oninput="document.title = 'typed ' + this.value"
          style="position:absolute;left:300px;top:600px;width:320px;height:34px;box-sizing:border-box">
        <div id="expiry-helper-msg"
          style="position:absolute;left:300px;top:640px;width:320px;height:20px">The format is mm / yy</div>
        <script>
          // Smaller than it was put at, as the page under a bar is.
          setInterval(() => { if (innerHeight >= 800) resizeTo(outerWidth, outerHeight - 60); }, 100);
        </script>"#,
    )
    .unwrap();
    let shop = dir.path().join("shop.html");
    std::fs::write(
        &shop,
        format!(
            r#"<!doctype html><title>shop</title><body style="margin:0">
            <button style="position:absolute;left:0;top:0;width:200px;height:60px"
              onclick="window.open('file://{}', 'pay', 'width=450,height=600')">Pay</button>"#,
            pay.display()
        ),
    )
    .unwrap();
    let (_agent, _catalog, live) =
        taken_at(dir.path(), &format!("file://{}", shop.display())).await;
    live.input(None, click(100.0, 30.0)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let (told, shown) = loop {
        let status = live.status().await;
        if status.tabs.len() == 2
            && let Some(frame) = live.frame(None, 80, None).await.unwrap()
            && status
                .tabs
                .iter()
                .any(|t| Some(&t.id) == status.active_tab.as_ref() && t.title == "pay")
            && frame.height < status.viewport.1
        {
            break (status.viewport, (frame.width, frame.height));
        }
        assert!(Instant::now() < deadline, "the window never shrank");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    // The human clicks the middle of the field as they see it, and the
    // viewer scales the point from the picture into the viewport it was told.
    let (x, y) = (460.0, 617.0);
    let scale = |v: f64, from: u32, to: u32| v * f64::from(to) / f64::from(from);
    let at = (scale(x, shown.0, told.0), scale(y, shown.1, told.1));
    assert_eq!(
        live.input(None, click(at.0, at.1)).await.unwrap(),
        Some(true)
    );
    live.input(None, vec![Input::Text("1229".into())])
        .await
        .unwrap();
    until("the typing to reach the field", || async {
        live.status()
            .await
            .tabs
            .iter()
            .any(|t| t.title == "typed 1229")
    })
    .await;
}
