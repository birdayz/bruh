#![cfg(unix)]
//! The desktop, for real.
//!
//! `#[ignore]`d: the suite must pass on a machine with no compositor, and
//! nothing in `cargo test` may photograph anybody's screen without being asked.
//!
//! ```text
//! cargo test -p bruh-desktop -- --ignored --nocapture
//! ```
//!
//! What this proves that the unit tests cannot: that sway's idea of a window's
//! rectangle and `grim`'s idea of the same rectangle agree, on a machine whose
//! outputs have different scales. That agreement is the entire premise of the
//! coordinate design, and it is not something to assume.

use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use bruh_desktop::Desktop;
use serde_json::json;

async fn call(d: &Desktop, args: serde_json::Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::path::PathBuf::from("."),
    };
    match d.run(args.clone(), &ctx).await {
        ToolOut::Done(done) => {
            assert!(!done.is_error, "{args} failed:\n{}", done.text);
            done
        }
        ToolOut::Deferred(_) => panic!("a desktop action deferred"),
    }
}

/// Width and height from a PNG's header, so a capture can be checked against
/// the size it claimed.
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    Some((
        u32::from_be_bytes(bytes[16..20].try_into().ok()?),
        u32::from_be_bytes(bytes[20..24].try_into().ok()?),
    ))
}

#[tokio::test]
#[ignore = "needs a real sway session"]
async fn sees_this_desktop() {
    let Some(desktop) = Desktop::detect().await else {
        panic!("no backend: this needs a sway session with grim");
    };
    let dir = tempfile::tempdir().unwrap();
    let desktop = desktop.with_shots_in(dir.path().to_path_buf());

    // 1. The screens, with their scales. On a mixed-scale desktop these differ,
    //    which is why a capture states its mapping instead of assuming one.
    let outputs = call(&desktop, json!({ "action": "outputs" })).await;
    assert!(outputs.text.contains("scale"), "{}", outputs.text);
    assert!(outputs.text.contains("logical"), "{}", outputs.text);

    // 2. The windows, with where they are and whether they can be seen.
    let windows = call(&desktop, json!({ "action": "windows" })).await;
    assert!(
        windows.images.is_empty(),
        "listing windows photographed something"
    );
    let visible = windows
        .text
        .lines()
        .find(|l| l.contains("(visible)") || l.contains("(focused)"))
        .expect("no visible window to work with");
    let id: i64 = visible
        .split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
        .expect("no id at the start of a window line");

    // 3. A capture of that window. The image has to be the size the mapping
    //    said, or every coordinate derived from it is wrong.
    let shot = call(
        &desktop,
        json!({ "action": "capture", "window": id.to_string() }),
    )
    .await;
    assert_eq!(shot.images.len(), 1, "{}", shot.text);
    let claimed = shot
        .text
        .lines()
        .find_map(|l| {
            let at = l.find("image ")? + 6;
            let spec = l[at..].split_whitespace().next()?;
            let (w, h) = spec.split_once('x')?;
            Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
        })
        .unwrap_or_else(|| panic!("no mapping in:\n{}", shot.text));

    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&shot.images[0].data)
        .expect("the capture was not base64");
    let actual = png_size(&bytes).expect("the capture was not a PNG");
    assert_eq!(
        actual, claimed,
        "the image is {actual:?} and the mapping claimed {claimed:?} — every coordinate read off \
         it would be wrong"
    );
    // Within the budget the tool promises.
    assert!(actual.0 <= 1280 && actual.1 <= 1280, "{actual:?}");
    // And a copy reached the disk, in the directory this test owns.
    assert!(
        shot.text.contains(dir.path().to_str().unwrap()),
        "{}",
        shot.text
    );

    // 4. The refusal that is the whole reason this tool has no input yet: a
    //    window nobody can see cannot be photographed.
    if let Some(hidden) = windows.text.lines().find(|l| l.contains("(hidden)")) {
        let hidden_id: i64 = hidden.split_whitespace().next().unwrap().parse().unwrap();
        let ctx = ToolCtx {
            cwd: std::path::PathBuf::from("."),
        };
        let refused = match desktop
            .run(
                json!({ "action": "capture", "window": hidden_id.to_string() }),
                &ctx,
            )
            .await
        {
            ToolOut::Done(d) => d,
            ToolOut::Deferred(_) => panic!("deferred"),
        };
        assert!(refused.is_error, "photographed a window nobody can see");
        assert!(refused.text.contains("not showing"), "{}", refused.text);
        assert!(refused.images.is_empty());
        // Deliberately not printing the message: it names a window, and a
        // window title is whatever someone happens to be doing.
        eprintln!("refused a hidden window, as it should");
    } else {
        eprintln!("(no hidden window open, so that refusal went untested)");
    }

    // 5. A name nobody has, and an id nobody has, both say how to find out.
    let ctx = ToolCtx {
        cwd: std::path::PathBuf::from("."),
    };
    for bad in ["definitely-not-an-app-xyz", "999999"] {
        let out = match desktop
            .run(json!({ "action": "capture", "window": bad }), &ctx)
            .await
        {
            ToolOut::Done(d) => d,
            ToolOut::Deferred(_) => panic!("deferred"),
        };
        assert!(out.is_error, "{bad} matched something");
        assert!(out.text.contains("`windows`"), "{}", out.text);
    }
}
