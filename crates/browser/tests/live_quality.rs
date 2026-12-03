//! How good the live view's video looks, against a real Firefox: a second
//! Firefox is the viewer, and its decoded frames are compared with the page's
//! own screenshot (PSNR of luma) at rest, as a jump settles, and after a
//! scroll over text and pictures; bitrate, quantizer and the agent Firefox's
//! CPU are printed for scrolling. `#[ignore]`d: it needs Firefox. No network,
//! the page is a file.
//!
//! ```text
//! cargo test -p bruh-browser --test live_quality -- --ignored --nocapture
//! ```
//!
//! For comparing settings by hand: `PREFS="pref=value;…"` adds Firefox
//! preferences to the agent's profile, `CODEC=VP8` puts a codec first in the
//! offer the viewer answers.
use std::sync::Arc;
use std::time::Duration;

use bruh_browser::{Browser, BrowserCatalog};
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};

async fn run(b: &Browser, args: Value) -> Done {
    match b.run(args, &ToolCtx { cwd: ".".into() }).await {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("deferred"),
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

fn browser(dir: &std::path::Path, name: &str, prefs: &str) -> Browser {
    let profile = dir.join(format!("{name}-profile"));
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("user.js"), prefs).unwrap();
    Browser::detect()
        .unwrap()
        .with_profile(profile)
        .with_shots_in(dir.join(format!("{name}-shots")))
        .with_viewport(1280, 800)
        .with_headless(true)
}

/// The offer with `codec`'s payload types first on the video line.
fn prefer(offer: &str, codec: &str) -> String {
    let pts: Vec<String> = offer
        .lines()
        .filter_map(|l| l.strip_prefix("a=rtpmap:"))
        .filter(|l| {
            l.split(' ').nth(1).is_some_and(|c| {
                c.to_ascii_uppercase()
                    .starts_with(&format!("{}/", codec.to_ascii_uppercase()))
            })
        })
        .map(|l| l.split(' ').next().unwrap().to_string())
        .collect();
    offer
        .split("\r\n")
        .map(|l| {
            if let Some(rest) = l.strip_prefix("m=video ") {
                let mut f: Vec<&str> = rest.split(' ').collect();
                let (head, list) = f.split_at_mut(2);
                let mut list: Vec<&str> = list.to_vec();
                list.sort_by_key(|pt| if pts.iter().any(|p| p == pt) { 0 } else { 1 });
                format!("m=video {} {}", head.join(" "), list.join(" "))
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

const PAGE: &str = r#"<!doctype html><title>q</title><style>
body { margin: 24px 48px; font: 15px/1.45 sans-serif; color: #202122; background: #fff; }
h2 { font: 22px serif; border-bottom: 1px solid #a2a9b1; }
</style><body>"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real Firefox"]
async fn the_video_is_av1_and_sharp_at_rest_after_a_jump_and_after_scrolling() {
    let dir = tempfile::tempdir().unwrap();
    let mut page = PAGE.to_string();
    for n in 0..60 {
        if n % 3 == 0 {
            page.push_str("<canvas class=noise width=560 height=220 style='float:right;margin:0 0 8px 12px'></canvas>");
        }
        page.push_str(&format!("<h2>Section {n}: real-time communication</h2><p>WebRTC (Web Real-Time Communication) is a free and open-source project providing web browsers and mobile applications with real-time communication via application programming interfaces. It allows audio and video communication and streaming to work inside web pages by allowing direct peer-to-peer communication, eliminating the need to install plugins or download native apps. Paragraph {n}, with <a href='#'>a link</a> and <b>bold text</b>, 0123456789.</p>"));
    }
    page.push_str("<script>for (const c of document.querySelectorAll('canvas.noise')) { const g = c.getContext('2d'); const d = g.createImageData(c.width, c.height); for (let i = 0; i < d.data.length; i += 4) { const v = (Math.sin(i / 97) * 60 + Math.random() * 120) | 0; d.data[i] = v + 60; d.data[i + 1] = v; d.data[i + 2] = 200 - v; d.data[i + 3] = 255; } g.putImageData(d, 0, 0); }</script>");
    std::fs::write(dir.path().join("page.html"), page).unwrap();
    let viewer_page = dir.path().join("viewer.html");
    std::fs::write(
        &viewer_page,
        "<!doctype html><title>viewer</title><body style='margin:0'></body>",
    )
    .unwrap();

    let prefs: String = std::env::var("PREFS")
        .unwrap_or_default()
        .split(';')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap();
            format!("user_pref(\"{k}\", {v});\n")
        })
        .collect();
    let catalog = BrowserCatalog::new();
    let agent = Arc::new(browser(dir.path(), "agent", &prefs).with_catalog(catalog.clone()));
    catalog.register("root", &agent);
    let live = catalog.get("root").unwrap();
    let out = run(
        &agent,
        json!({"action": "navigate", "url": format!("file://{}/page.html", dir.path().display())}),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);

    let viewer = browser(
        dir.path(),
        "viewer",
        "user_pref(\"security.fileuri.strict_origin_policy\", false);\n",
    );
    run(
        &viewer,
        json!({"action": "navigate", "url": format!("file://{}", viewer_page.display())}),
    )
    .await;

    let (stream, offer) = live.start_stream(None).await.unwrap();
    let offer = match std::env::var("CODEC") {
        Ok(c) if !c.is_empty() => prefer(&offer, &c),
        _ => offer,
    };
    let answer = eval(&viewer, &format!(r#"(async () => {{
        const video = document.createElement("video"); video.muted = true; video.autoplay = true;
        document.body.appendChild(video);
        const pc = new RTCPeerConnection({{ iceServers: [] }}); window.__pc = pc; window.__video = video;
        pc.ontrack = e => {{ video.srcObject = e.streams[0] || new MediaStream([e.track]); video.play().catch(() => {{}}); }};
        await pc.setRemoteDescription({{ type: "offer", sdp: {offer} }});
        await pc.setLocalDescription(await pc.createAnswer());
        await new Promise(r => {{ if (pc.iceGatheringState === "complete") return r(); pc.addEventListener("icegatheringstatechange", () => pc.iceGatheringState === "complete" && r()); setTimeout(r, 2500); }});
        return JSON.stringify(pc.localDescription.sdp);
    }})()"#, offer = serde_json::to_string(&offer).unwrap())).await;
    let answer: String = serde_json::from_str(&answer).unwrap();
    live.answer_stream(&stream, &answer).await.unwrap();
    let codec = answer
        .lines()
        .find(|l| l.starts_with("m=video"))
        .and_then(|l| l.split(' ').nth(3))
        .and_then(|pt| {
            answer
                .lines()
                .find(|l| l.starts_with(&format!("a=rtpmap:{pt} ")))
        })
        .unwrap_or("?")
        .to_string();

    // Sampling helpers in the viewer.
    eval(&viewer, r#"(() => {
        window.__stat = async () => { const o = {}; (await __pc.getStats()).forEach(s => { if (s.type === "inbound-rtp" && s.kind === "video") Object.assign(o, { bytes: s.bytesReceived, frames: s.framesDecoded, qp: s.qpSum, w: s.frameWidth, h: s.frameHeight }); }); return o; };
        window.__psnr = (src) => new Promise((resolve) => {
            const img = new Image();
            img.onload = () => {
                const v = __video, w = 1280, h = 800;
                const a = document.createElement("canvas"); a.width = w; a.height = h;
                const b = document.createElement("canvas"); b.width = w; b.height = h;
                a.getContext("2d").drawImage(v, 0, 0, w, h); b.getContext("2d").drawImage(img, 0, 0, w, h);
                const x = a.getContext("2d").getImageData(0, 0, w, h).data, y = b.getContext("2d").getImageData(0, 0, w, h).data;
                let se = 0;
                for (let i = 0; i < x.length; i += 4) { const ly = 0.299 * x[i] + 0.587 * x[i + 1] + 0.114 * x[i + 2]; const ry = 0.299 * y[i] + 0.587 * y[i + 1] + 0.114 * y[i + 2]; se += (ly - ry) ** 2; }
                const mse = se / (w * h);
                resolve(mse === 0 ? 99 : +(10 * Math.log10(255 * 255 / mse)).toFixed(1));
            };
            img.onerror = () => resolve(-1);
            img.src = src + "?" + Math.random();
        });
        return "ok"; })()"#).await;
    for _ in 0..100 {
        if eval(
            &viewer,
            "String(__video.currentTime > 0.2 && __video.videoWidth > 0)",
        )
        .await
            == "true"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let reference = |name: &str| dir.path().join(format!("{name}.jpg"));
    let shoot = async |name: &str| {
        let f = live.frame(None, 100, None).await.unwrap().unwrap();
        std::fs::write(reference(name), &f.jpeg).unwrap();
        format!("file://{}", reference(name).display())
    };
    let psnr = async |src: &str| {
        eval(
            &viewer,
            &format!("__psnr({})", serde_json::to_string(src).unwrap()),
        )
        .await
    };

    // At rest.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let rest = psnr(&shoot("rest").await).await;

    // A change: jump to elsewhere on the page, then watch it sharpen.
    eval(&agent, "window.scrollTo(0, 3000); 'ok'").await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let jumped = shoot("jump").await;
    let mut ramp = vec![];
    for wait in [100, 250, 500, 1000, 2000] {
        tokio::time::sleep(Duration::from_millis(if ramp.is_empty() {
            wait
        } else {
            wait / 2
        }))
        .await;
        ramp.push(psnr(&jumped).await);
    }

    // CPU of the agent's Firefox, every process in its tree, in seconds.
    let cpu = || -> f64 {
        let tick = 100.0;
        let mut stats = vec![];
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let rest = &stat[stat.rfind(')').unwrap() + 2..];
            let f: Vec<&str> = rest.split(' ').collect();
            let cmd = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            stats.push((
                pid,
                f[1].parse::<u32>().unwrap(),
                f[11].parse::<f64>().unwrap() + f[12].parse::<f64>().unwrap(),
                cmd,
            ));
        }
        let roots: Vec<u32> = stats
            .iter()
            .filter(|s| s.3.contains("agent-profile"))
            .map(|s| s.0)
            .collect();
        let mut tree = roots.clone();
        loop {
            let more: Vec<u32> = stats
                .iter()
                .filter(|s| tree.contains(&s.1) && !tree.contains(&s.0))
                .map(|s| s.0)
                .collect();
            if more.is_empty() {
                break;
            }
            tree.extend(more);
        }
        stats
            .iter()
            .filter(|s| tree.contains(&s.0))
            .map(|s| s.2)
            .sum::<f64>()
            / tick
    };
    let cpu_before = cpu();
    // Motion: a smooth scroll for five seconds.
    eval(&agent, "(() => { const end = performance.now() + 5000; const step = () => { if (performance.now() < end) { scrollBy(0, 14); requestAnimationFrame(step); } }; requestAnimationFrame(step); return 'ok'; })()").await;
    let mut motion = vec![];
    let mut a: Value =
        serde_json::from_str(&eval(&viewer, "__stat().then(JSON.stringify)").await).unwrap();
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let b: Value =
            serde_json::from_str(&eval(&viewer, "__stat().then(JSON.stringify)").await).unwrap();
        let frames = b["frames"].as_f64().unwrap_or(0.0) - a["frames"].as_f64().unwrap_or(0.0);
        let kbps = (b["bytes"].as_f64().unwrap_or(0.0) - a["bytes"].as_f64().unwrap_or(0.0)) * 8.0
            / 1000.0;
        let qp = if frames > 0.0 {
            (b["qp"].as_f64().unwrap_or(0.0) - a["qp"].as_f64().unwrap_or(0.0)) / frames
        } else {
            0.0
        };
        motion.push(format!(
            "{:.0}kbps/{:.0}fps/qp{:.0}/{}x{}",
            kbps, frames, qp, b["w"], b["h"]
        ));
        a = b;
    }
    let cores = (cpu() - cpu_before) / 5.0;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let after = psnr(&shoot("after").await).await;
    eprintln!("CPU while scrolling: {cores:.2} cores");
    eprintln!(
        "codec={codec} | rest PSNR {rest} dB | after jump PSNR @100/250/500/1000/2000ms: {} | motion: {} | settled after motion {after} dB",
        ramp.join(" "),
        motion.join(" ")
    );
    if std::env::var("CODEC").is_ok_and(|c| !c.is_empty())
        || std::env::var("PREFS").is_ok_and(|p| !p.is_empty())
    {
        return;
    }
    // 40 dB is clean text; VP8 needed a second after a jump to get there, and
    // scrolled blocky.
    let db = |s: &str| s.parse::<f64>().unwrap_or(0.0);
    assert!(codec.contains("AV1/"), "{codec}");
    assert!(db(&rest) >= 40.0, "at rest: {rest}");
    assert!(db(&ramp[2]) >= 40.0, "half a second after a jump: {ramp:?}");
    assert!(db(&after) >= 40.0, "after scrolling: {after}");
}
