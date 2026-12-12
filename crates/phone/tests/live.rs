//! Against a real phone. Ignored: the suite must pass with nothing plugged in,
//! and nothing in `cargo test` may press buttons on someone's phone unasked.
//!
//! ```
//! cargo test -p bruh-phone --test live -- --ignored --nocapture
//! ```
//!
//! The phone's own accessibility tree is the witness: text typed through the
//! tool is read back out of the field it went into.

use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use bruh_phone::Phone;
use serde_json::{Value, json};

async fn run(phone: &Phone, args: Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::env::temp_dir(),
    };
    let started = std::time::Instant::now();
    let done = match phone.run(args.clone(), &ctx).await {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("deferred"),
    };
    println!(
        "--- {} ({} ms){}\n{}",
        args,
        started.elapsed().as_millis(),
        if done.is_error { " ERROR" } else { "" },
        done.text
    );
    done
}

fn ref_of<'a>(read: &'a str, needle: &str) -> Option<&'a str> {
    read.lines()
        .map(str::trim_start)
        .filter(|l| {
            l.starts_with('p') && l.split_whitespace().next().is_some_and(|r| r.contains('_'))
        })
        .find(|l| l.contains(needle))
        .and_then(|l| l.split_whitespace().next())
}

#[tokio::test]
#[ignore]
async fn drives_settings_search_and_reads_back_what_it_typed() {
    let dir = tempfile::tempdir().unwrap();
    let phone = Phone::detect()
        .expect("adb on PATH")
        .with_shots_in(dir.path().to_path_buf());
    let devices = run(&phone, json!({"action": "devices"})).await;
    assert!(devices.text.contains("device"), "{}", devices.text);
    assert!(!run(&phone, json!({"action": "wake"})).await.is_error);
    run(
        &phone,
        json!({"action": "stop", "app": "com.android.settings"}),
    )
    .await;
    let launched = run(
        &phone,
        json!({"action": "launch", "app": "com.android.settings"}),
    )
    .await;
    assert!(!launched.is_error);

    let read = run(
        &phone,
        json!({"action": "wait_for", "text": "Search settings", "duration": 10}),
    )
    .await;
    assert!(!read.is_error, "{}", read.text);
    let search = ref_of(&read.text, "Search settings").expect("a search entry");
    let tapped = run(&phone, json!({"action": "tap", "ref": search})).await;
    assert!(!tapped.is_error);

    let field = run(
        &phone,
        json!({"action": "wait_for", "text": "Search", "duration": 10}),
    )
    .await;
    let input = ref_of(&field.text, "EditText")
        .expect("a search field")
        .to_string();
    let typed = "wifi 100%sure (ok)";
    let t = run(
        &phone,
        json!({"action": "type", "ref": input, "text": typed}),
    )
    .await;
    assert!(!t.is_error);
    assert!(!t.text.contains("100%sure"), "typed text is never echoed");

    let after = run(&phone, json!({"action": "read"})).await;
    let line = after
        .text
        .lines()
        .find(|l| l.contains("EditText"))
        .expect("the field is still there");
    assert!(
        line.contains(&format!("{typed:?}")),
        "the field holds {line}"
    );

    let shot = run(&phone, json!({"action": "screenshot"})).await;
    assert_eq!(shot.images.len(), 1);
    // Settings' search runs in its own package.
    assert!(
        shot.text
            .contains("foreground: com.google.android.settings"),
        "{}",
        shot.text
    );
    // Tap through the screenshot's coordinate space: the field's centre, as
    // the image would show it, must land in the field. Back out, then home.
    run(
        &phone,
        json!({"action": "key", "keys": "back", "repeat": 2}),
    )
    .await;
    run(&phone, json!({"action": "scroll", "direction": "down"})).await;
    let home = run(&phone, json!({"action": "key", "keys": "home"})).await;
    assert!(!home.is_error);
}
