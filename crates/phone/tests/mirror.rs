//! The live mirror against a real phone. Ignored, like `live.rs`.
//!
//! ```
//! cargo test -p bruh-phone --test mirror -- --ignored --nocapture
//! ```

use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use bruh_phone::Phone;
use bruh_phone::live::{self, Frame, msg};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

async fn run(phone: &Phone, args: Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::env::temp_dir(),
    };
    match phone.run(args, &ctx).await {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("deferred"),
    }
}

fn ref_of(read: &str, needle: &str) -> Option<String> {
    read.lines()
        .map(str::trim_start)
        .filter(|l| l.starts_with('p'))
        .find(|l| l.contains(needle))
        .and_then(|l| l.split_whitespace().next())
        .map(str::to_string)
}

#[tokio::test]
#[ignore]
async fn streams_video_and_types_through_the_mirror() {
    let hub = live::hub().expect("adb on PATH");
    let phone = Phone::detect().unwrap();
    let devices = run(&phone, json!({"action": "devices"})).await;
    let serial = devices.text.split(['(', ')']).nth(1).unwrap().to_string();

    let started = Instant::now();
    let mirror = hub.mirror(&serial).await.expect("mirror starts");
    println!("mirror up in {} ms", started.elapsed().as_millis());
    let (first, mut rx) = mirror.subscribe().await;
    let mut session = first.iter().find_map(|f| match f {
        Frame::Session { width, height } => Some((*width, *height)),
        _ => None,
    });
    let mut config = first
        .iter()
        .any(|f| matches!(f, Frame::Packet { config: true, .. }));
    // The SPS says which profile the encoder agreed to: 0x64 is High.
    let profile = first.iter().find_map(|f| match f {
        Frame::Packet {
            config: true, data, ..
        } => data
            .windows(5)
            .find(|w| w[..4] == [0, 0, 1, 0x67] || w[..4] == [0, 0, 0, 1])
            .and_then(|_| data.windows(4).position(|w| w == [0, 0, 1, 0x67]))
            .map(|i| data[i + 4]),
        _ => None,
    });
    println!("profile_idc {profile:?}");
    assert_eq!(
        profile,
        Some(100),
        "the encoder was asked for High; a phone that refuses it falls back to its defaults"
    );
    let mut key = None;
    let mut packets = 0;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && (session.is_none() || !config || key.is_none()) {
        match tokio::time::timeout(Duration::from_secs(1), rx.recv()).await {
            Ok(Ok(Frame::Session { width, height })) => session = Some((width, height)),
            Ok(Ok(Frame::Packet { config: true, .. })) => config = true,
            Ok(Ok(Frame::Packet {
                key: true, data, ..
            })) => {
                packets += 1;
                key = Some(data.len());
            }
            Ok(Ok(Frame::Packet { .. })) => packets += 1,
            Ok(Ok(Frame::Ended { why })) => panic!("ended: {why}"),
            _ => {}
        }
    }
    println!("session {session:?}, config {config}, key frame {key:?} after {packets} packets");
    let size = session.expect("a session");
    assert!(config && key.is_some());
    assert_eq!(mirror.size(), Some(size));
    assert!(size.0.max(size.1) <= 1280);

    // Into Settings' search field, through the tool; then text through the mirror.
    run(
        &phone,
        json!({"action": "stop", "app": "com.android.settings"}),
    )
    .await;
    run(
        &phone,
        json!({"action": "launch", "app": "com.android.settings"}),
    )
    .await;
    let read = run(
        &phone,
        json!({"action": "wait_for", "text": "Search settings"}),
    )
    .await;
    let search = ref_of(&read.text, "\"Search settings\"").unwrap();
    run(&phone, json!({"action": "tap", "ref": search})).await;
    run(&phone, json!({"action": "wait_for", "text": "Search"})).await;

    mirror.send(msg::text("hello mirror ")).await.unwrap();
    mirror.send(msg::paste(1, "Grüße ✓")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let after = run(&phone, json!({"action": "read"})).await;
    let field = after
        .text
        .lines()
        .find(|l| l.contains("EditText"))
        .unwrap()
        .to_string();
    println!("field: {field}");
    assert!(field.contains("hello mirror Grüße ✓"), "{field}");

    // A touch through the mirror, in video coordinates: the Back button at
    // the top left of the search bar, the field's row. Then home by key.
    let back = ref_of(&after.text, "\"Back\"").unwrap();
    let _ = back;
    mirror.send(msg::key(true, 3)).await.unwrap();
    mirror.send(msg::key(false, 3)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let home = run(&phone, json!({"action": "screenshot"})).await;
    println!("{}", home.text);
    assert!(
        home.text.contains("launcher"),
        "home through the mirror: {}",
        home.text
    );

    // A tap in video space on the launcher's search/home area would need a
    // layout; a swipe up from the bottom opens the app drawer on Pixel
    // launchers, which read can confirm.
    let (w, h) = size;
    let (x, y0, y1) = (w as i32 / 2, h as i32 * 85 / 100, h as i32 * 35 / 100);
    mirror
        .send(msg::touch(msg::DOWN, x, y0, size))
        .await
        .unwrap();
    for i in 1..=10 {
        mirror
            .send(msg::touch(msg::MOVE, x, y0 + (y1 - y0) * i / 10, size))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(16)).await;
    }
    mirror.send(msg::touch(msg::UP, x, y1, size)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let drawer = run(&phone, json!({"action": "read"})).await;
    let apps = drawer
        .text
        .lines()
        .filter(|l| l.contains("TextView"))
        .count();
    println!("after swipe: {} text views", apps);
    assert!(
        drawer.text.contains("Settings") && apps > 8,
        "the app drawer opened: {}",
        drawer.text
    );
    mirror.send(msg::key(true, 3)).await.unwrap();
    mirror.send(msg::key(false, 3)).await.unwrap();
    drop(mirror);
}
