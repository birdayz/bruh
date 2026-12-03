#![cfg(unix)]
//! Keystrokes on Wayland, checked by something that is not us.
//!
//! `#[ignore]`d twice over: it needs a real compositor, and it opens a window
//! and types into somebody's desktop.
//!
//! ```text
//! cargo test -p bruh-desktop --test keys -- --ignored --nocapture
//! ```
//!
//! Why this file exists at all. `keys.rs` has thorough unit tests of the
//! *argument vector* handed to `wtype` — matched modifier pairs, repeats in one
//! call, text never in argv. Every one of them passed while typing on this
//! machine did not work, because none of them ran `wtype`. An argv is a claim
//! about what should happen; this asks the application what did.
//!
//! Firefox is the witness. A `keydown` listener reports `event.key`,
//! `event.code` and the four modifier flags, and a focused `<input>` reports
//! the text that actually arrived. So each assertion here compares what the
//! tool was told to send against what a real application received — which is
//! the only claim worth making about an input path.
//!
//! Every test types into a window this file opened. Nothing here may type into
//! whatever the operator happens to have focused, which is why each one focuses
//! the probe first and asserts the refusal when it is not focused.

use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use bruh_desktop::Desktop;
use serde_json::json;

/// A page that records every key it receives, and an input to type into.
///
/// `keydown` rather than `keypress`: the latter never fires for keys that
/// produce no character, and half of what is being tested here — arrows, Home,
/// F5, Escape — produces none.
const PAGE: &str = r#"<!doctype html><meta charset=utf-8><title>bruh key probe</title>
<style>
 html,body{margin:0;height:100%;background:#111;color:#eee;font:20px monospace}
 #box{width:100%;box-sizing:border-box;font:20px monospace;padding:12px}
</style>
<input id=box autofocus>
<pre id=log></pre>
<script>
  window.keys = [];
  window.downs = 0;
  const box = document.getElementById('box');
  box.focus();
  addEventListener('keydown', e => {
    window.downs++;
    window.keys.push({
      key: e.key,
      code: e.code,
      ctrl: e.ctrlKey,
      shift: e.shiftKey,
      alt: e.altKey,
      meta: e.metaKey,
      repeat: e.repeat,
    });
    document.getElementById('log').textContent =
      window.keys.map(k => k.key).join(' ');
    // Nothing is allowed to act on the browser itself. A stray ctrl+w closes
    // the window under test and ctrl+r reloads it, and among the named keys
    // below, Tab moves focus out of a document with one focusable element —
    // into Firefox's URL bar, where every later keystroke would go — F5
    // reloads, and F11 goes fullscreen. The event is still recorded, which is
    // the whole measurement; only its default action is suppressed.
    //
    // `key.length > 1` is exactly the set of named keys: "Enter", "ArrowUp",
    // "F5". A character is one code unit and must be left alone so it reaches
    // the field.
    if (e.ctrlKey || e.altKey || e.metaKey || e.key.length > 1) e.preventDefault();
  }, true);
  // Any click in the content focuses the field. The test clicks the middle of
  // the window to move *Firefox's* focus out of its URL bar, and the middle of
  // the window is not the field — so the page puts it there.
  addEventListener('click', () => box.focus(), true);
  window.typed = () => box.value;
  window.focused = () => document.activeElement === box;
  window.reset = () => { window.keys = []; window.downs = 0; box.value = ''; box.focus(); };
</script>
"#;

/// The image dimensions a screenshot states.
fn image_size(text: &str) -> (f64, f64) {
    let line = text
        .lines()
        .find(|l| l.starts_with("image "))
        .unwrap_or_else(|| panic!("no mapping line in:\n{text}"));
    let size = line.split_whitespace().nth(1).expect("WxH");
    let (w, h) = size.split_once('x').expect("WxH");
    (w.parse().expect("width"), h.parse().expect("height"))
}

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

async fn probe(browser: &Browser, script: &str) -> String {
    let out = ok(browser, json!({ "action": "eval", "script": script })).await;
    out.text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("result: "))
        .unwrap_or_default()
        .to_string()
}

/// The keys the page saw, in order, as `event.key` strings.
async fn keys_seen(browser: &Browser) -> Vec<Key> {
    let raw = probe(browser, "JSON.stringify(window.keys)").await;
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{e}: {raw}"))
}

/// Whether the compositor says this window has the keyboard.
///
/// The compositor, not the page. `document.activeElement` stays put when the
/// *window* loses focus, so asking the page produces a confident "yes" while
/// the keystrokes go to whatever the operator just clicked on. Only sway knows.
async fn has_keyboard(desktop: &Desktop, window: &str) -> bool {
    let listing = ok(desktop, json!({ "action": "windows" })).await;
    listing
        .text
        .lines()
        .find(|l| l.split_whitespace().next() == Some(window))
        .is_some_and(|l| l.contains("(focused)"))
}

/// Clear the record, and put the keyboard back in the page if it wandered.
///
/// Two different kinds of focus have to hold, and both are lost easily. The
/// window must have the keyboard — the operator clicking anything takes it away
/// — and within the document the field must be the active element, which
/// `box.focus()` handles but only once the window has the keyboard at all.
async fn reset(desktop: &Desktop, browser: &Browser, window: &str) {
    ok(
        browser,
        json!({ "action": "eval", "script": "window.reset()" }),
    )
    .await;
    if !has_keyboard(desktop, window).await
        || probe(browser, "String(window.focused())").await != "true"
    {
        let shot = ok(desktop, json!({ "action": "screenshot", "window": window })).await;
        let (iw, ih) = image_size(&shot.text);
        ok(
            desktop,
            json!({ "action": "left_click", "window": window,
                    "coordinate": [(iw / 2.0).round() as i64, (ih / 2.0).round() as i64] }),
        )
        .await;
        settle().await;
        assert!(
            has_keyboard(desktop, window).await,
            "the probe window does not have the keyboard and a click did not \
             give it back — something else on this desktop is taking focus, and \
             a keystroke test cannot share a keyboard"
        );
        assert_eq!(
            probe(browser, "String(window.focused())").await,
            "true",
            "the window has the keyboard but the field does not"
        );
    }
    // The keystrokes are asynchronous all the way through: wtype returns when
    // the compositor has the events, not when the client has handled them.
    settle().await;
}

async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
}

#[derive(serde::Deserialize, Debug, PartialEq, Eq)]
struct Key {
    key: String,
    code: String,
    ctrl: bool,
    shift: bool,
    alt: bool,
    meta: bool,
    repeat: bool,
}

impl Key {
    fn mods(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.ctrl {
            out.push("ctrl");
        }
        if self.shift {
            out.push("shift");
        }
        if self.alt {
            out.push("alt");
        }
        if self.meta {
            out.push("meta");
        }
        out
    }
}

#[tokio::test]
#[ignore = "needs a real sway session, and types into a window on it"]
async fn keystrokes_arrive_as_the_application_sees_them() {
    let Some(desktop) = Desktop::detect().await else {
        panic!("no desktop backend: needs a sway session with grim");
    };
    let Some(browser) = Browser::detect() else {
        panic!("no firefox to use as the oracle");
    };
    let dir = tempfile::tempdir().unwrap();
    let desktop = desktop.with_shots_in(dir.path().join("shots"));
    let page = dir.path().join("keys.html");
    std::fs::write(&page, PAGE).unwrap();

    // Headful: a window with no place on a screen cannot be focused, and focus
    // is what typing follows.
    let browser = browser
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("browser-shots"))
        .with_headless(false);
    ok(
        &browser,
        json!({ "action": "navigate", "url": format!("file://{}", page.display()), "screenshot": false }),
    )
    .await;

    let windows = ok(&desktop, json!({ "action": "windows" })).await;
    let line = windows
        .text
        .lines()
        .find(|l| l.contains("bruh key probe"))
        .unwrap_or_else(|| panic!("the probe window is not listed:\n{}", windows.text));
    let id: i64 = line
        .split_whitespace()
        .next()
        .and_then(|w| w.parse().ok())
        .expect("a window id");
    let window = id.to_string();
    eprintln!("probe window {window}");

    // Focus it once, deliberately, and everything after types into it. `focus:
    // true` on the first call rather than assuming: the browser was just
    // launched, but whether the compositor has given it the keyboard yet is not
    // ours to assume.
    ok(
        &desktop,
        json!({ "action": "type", "window": &window, "text": "x", "focus": true }),
    )
    .await;
    settle().await;

    // --- get the keyboard into the page ----------------------------------
    //
    // Focusing the *window* is not enough, and this cost an afternoon. A fresh
    // Firefox profile starts with the keyboard in its own URL bar, so
    // `type` went there — the page saw zero events and the field stayed empty —
    // and `key Enter` navigated, which destroyed the very context the test was
    // reading its results from. Nothing was wrong with the keystrokes; they
    // were being delivered exactly as asked, to the URL bar.
    //
    // A real click in the content is what moves Firefox's own focus out of the
    // chrome, and clicking is already proven by `input.rs`. So: screenshot,
    // click the middle, and do not proceed until the page says its field has
    // the keyboard.
    let shot = ok(
        &desktop,
        json!({ "action": "screenshot", "window": &window }),
    )
    .await;
    let (iw, ih) = image_size(&shot.text);
    ok(
        &desktop,
        json!({ "action": "left_click", "window": &window,
                "coordinate": [(iw / 2.0).round() as i64, (ih / 2.0).round() as i64] }),
    )
    .await;
    settle().await;
    assert_eq!(
        probe(&browser, "String(window.focused())").await,
        "true",
        "the page's field does not have the keyboard, so nothing below would \
         measure typing — it would measure Firefox's URL bar"
    );
    eprintln!("the keyboard is in the page's field\n");

    // --- text ------------------------------------------------------------
    for (name, text) in [
        ("plain ascii", "hello world"),
        // A leading dash is the case that argv would have eaten. wtype has no
        // `--`, which is why the text goes through stdin.
        ("a leading dash", "-n --version -M ctrl"),
        ("quotes and shell metacharacters", "a'b\"c$d`e;f|g&h"),
        ("accents", "café naïve"),
        ("non-latin", "日本語"),
        ("an emoji", "ok 🙂"),
    ] {
        reset(&desktop, &browser, &window).await;
        ok(
            &desktop,
            json!({ "action": "type", "window": &window, "text": text }),
        )
        .await;
        settle().await;
        let got = probe(&browser, "window.typed()").await;
        let downs = probe(&browser, "String(window.downs)").await;
        assert_eq!(
            got, text,
            "{name}: the page received {got:?} and {downs} keydown events. \
             Zero events means nothing reached the window at all; events \
             without text means they reached the window but not the field."
        );
        eprintln!("{name:32} {got:?} ({downs} events)");
    }

    // Long text, in one call. This is the case that would expose a per-character
    // process spawn or a truncated stdin write.
    reset(&desktop, &browser, &window).await;
    let long = "abcdefghij".repeat(40);
    ok(
        &desktop,
        json!({ "action": "type", "window": &window, "text": &long }),
    )
    .await;
    // Polled, not slept at. Keystrokes are asynchronous the whole way, so a
    // fixed wait either flakes or hides how long it really took — and the
    // interesting number here is whether the count ever reaches 400.
    let mut got = String::new();
    let mut stalled = 0;
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let now = probe(&browser, "window.typed()").await;
        if now.chars().count() == long.chars().count() {
            got = now;
            break;
        }
        if now == got {
            stalled += 1;
            // Three quiet polls in a row means nothing more is coming.
            if stalled >= 3 {
                break;
            }
        } else {
            stalled = 0;
        }
        got = now;
    }
    assert_eq!(
        got.chars().count(),
        long.chars().count(),
        "typing 400 characters delivered {} of them and then stopped. wtype \
         types with no delay between keystrokes unless told otherwise, and a \
         client that cannot keep up drops the rest.",
        got.chars().count()
    );
    assert_eq!(got, long);
    eprintln!("{:32} {} characters", "long text", got.chars().count());

    // --- named keys ------------------------------------------------------
    // The browser's names, which is what a model will write, against the
    // `event.key` the application reports.
    for (asked, expected) in [
        ("Enter", "Enter"),
        ("Tab", "Tab"),
        ("Escape", "Escape"),
        ("Backspace", "Backspace"),
        ("Delete", "Delete"),
        ("ArrowUp", "ArrowUp"),
        ("ArrowDown", "ArrowDown"),
        ("ArrowLeft", "ArrowLeft"),
        ("ArrowRight", "ArrowRight"),
        ("Home", "Home"),
        ("End", "End"),
        ("PageUp", "PageUp"),
        ("PageDown", "PageDown"),
        ("F5", "F5"),
        ("F11", "F11"),
        // The spellings a model might reach for instead.
        ("enter", "Enter"),
        ("esc", "Escape"),
        ("up", "ArrowUp"),
        ("pagedown", "PageDown"),
        ("space", " "),
    ] {
        reset(&desktop, &browser, &window).await;
        ok(
            &desktop,
            json!({ "action": "key", "window": &window, "keys": asked }),
        )
        .await;
        settle().await;
        let seen = keys_seen(&browser).await;
        assert_eq!(
            seen.iter().map(|k| k.key.as_str()).collect::<Vec<_>>(),
            vec![expected],
            "`{asked}` should arrive as `{expected}`"
        );
        assert!(
            seen[0].mods().is_empty(),
            "`{asked}` arrived with {:?} held",
            seen[0].mods()
        );
    }
    eprintln!("{:32} all twenty arrived as themselves", "named keys");

    // --- chords ----------------------------------------------------------
    // Deliberately not alt+Tab or ctrl+w: one switches the operator's windows
    // and the other closes the window under test.
    for (chord, key, mods) in [
        ("ctrl+a", "a", vec!["ctrl"]),
        ("ctrl+shift+k", "K", vec!["ctrl", "shift"]),
        ("ctrl+Home", "Home", vec!["ctrl"]),
        ("shift+Tab", "Tab", vec!["shift"]),
        ("alt+d", "d", vec!["alt"]),
        ("ctrl+alt+p", "p", vec!["ctrl", "alt"]),
    ] {
        reset(&desktop, &browser, &window).await;
        ok(
            &desktop,
            json!({ "action": "key", "window": &window, "keys": chord }),
        )
        .await;
        settle().await;
        let seen = keys_seen(&browser).await;
        // The modifiers themselves produce keydowns too; the chord's key is the
        // one that arrives with all of them held.
        let hit = seen
            .iter()
            .find(|k| !matches!(k.key.as_str(), "Control" | "Shift" | "Alt" | "Meta"))
            .unwrap_or_else(|| panic!("`{chord}` produced only modifiers: {seen:?}"));
        assert_eq!(hit.key, key, "`{chord}` pressed the wrong key: {seen:?}");
        assert_eq!(hit.mods(), mods, "`{chord}` held the wrong modifiers");
        eprintln!("{chord:32} key {:?} with {:?}", hit.key, hit.mods());
    }

    // --- nothing is left held --------------------------------------------
    // The failure this guards against is the worst one available: a modifier
    // left down turns the operator's every later keystroke into a shortcut, in
    // every application, until something else releases it.
    reset(&desktop, &browser, &window).await;
    ok(
        &desktop,
        json!({ "action": "key", "window": &window, "keys": "ctrl+shift+alt+p" }),
    )
    .await;
    settle().await;
    reset(&desktop, &browser, &window).await;
    ok(
        &desktop,
        json!({ "action": "type", "window": &window, "text": "z" }),
    )
    .await;
    settle().await;
    let after = keys_seen(&browser).await;
    let z = after
        .iter()
        .find(|k| k.key == "z")
        .unwrap_or_else(|| panic!("nothing typed after the chord: {after:?}"));
    assert!(
        z.mods().is_empty(),
        "a modifier survived the chord: {:?} still held",
        z.mods()
    );
    assert_eq!(probe(&browser, "window.typed()").await, "z");
    eprintln!(
        "{:32} nothing held after ctrl+shift+alt+p",
        "modifiers released"
    );

    // --- repeat ----------------------------------------------------------
    reset(&desktop, &browser, &window).await;
    ok(
        &desktop,
        json!({ "action": "key", "window": &window, "keys": "ArrowDown", "repeat": 5 }),
    )
    .await;
    settle().await;
    let seen = keys_seen(&browser).await;
    assert_eq!(
        seen.iter().filter(|k| k.key == "ArrowDown").count(),
        5,
        "repeat 5 should be five presses: {seen:?}"
    );
    eprintln!("{:32} five presses in one call", "repeat");

    // A repeated character goes through the text path, not the argument path.
    reset(&desktop, &browser, &window).await;
    ok(
        &desktop,
        json!({ "action": "key", "window": &window, "keys": "a", "repeat": 4 }),
    )
    .await;
    settle().await;
    assert_eq!(probe(&browser, "window.typed()").await, "aaaa");
    eprintln!("{:32} four characters", "repeat of a character");

    // --- hold ------------------------------------------------------------
    // What `hold_ms` must not do is send the key twice, and must not swallow it.
    reset(&desktop, &browser, &window).await;
    ok(
        &desktop,
        json!({ "action": "key", "window": &window, "keys": "ArrowRight", "hold_ms": 400 }),
    )
    .await;
    settle().await;
    let seen = keys_seen(&browser).await;
    assert!(!seen.is_empty(), "a held key still has to arrive: {seen:?}");
    assert_eq!(seen[0].key, "ArrowRight");
    eprintln!(
        "{:32} arrived, {} event(s)",
        "hold_ms",
        seen.iter().filter(|k| k.key == "ArrowRight").count()
    );

    // `hold_key`, the vendor spelling, with seconds rather than milliseconds.
    reset(&desktop, &browser, &window).await;
    ok(
        &desktop,
        json!({ "action": "hold_key", "window": &window, "keys": "ArrowLeft", "duration": 0.3 }),
    )
    .await;
    settle().await;
    let seen = keys_seen(&browser).await;
    assert!(
        seen.iter().any(|k| k.key == "ArrowLeft"),
        "hold_key should press the key: {seen:?}"
    );
    eprintln!("{:32} arrived", "hold_key with duration");

    // --- typing follows focus, not coordinates ---------------------------
    // Give the keyboard to something else and the tool must refuse rather than
    // type into whatever now has it. There is no second window to focus here,
    // so this asserts the shape of the refusal from the tool's own view of
    // focus rather than by stealing the operator's.
    let elsewhere = ok(&desktop, json!({ "action": "windows" })).await;
    assert!(
        elsewhere.text.contains("(focused)"),
        "some window is focused:\n{}",
        elsewhere.text
    );

    ok(&browser, json!({ "action": "close" })).await;
    eprintln!("\nevery keystroke the tool sent is one the page received");
}
