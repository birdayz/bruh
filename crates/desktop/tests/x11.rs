//! The X11 backend, against a real X server, with X as its own oracle.
//!
//! Same shape as `input.rs` and for the same reason: asking the desktop tool
//! whether its own click landed proves only that it is self-consistent. Here the
//! independent witness is `xev`, which creates a window and prints every event
//! it receives with the coordinates it received them at. If the tool converts an
//! image coordinate wrongly, xev reports a different number.
//!
//! Ignored by default and needs a display, `xev`, `xdotool` and ImageMagick.
//! `tests/x11.sh` provides all four in a container:
//!
//! ```sh
//! crates/desktop/tests/x11.sh
//! ```

use std::process::Stdio;
use std::time::Duration;

use bruh_core::tool::{Tool, ToolCtx, ToolOut};
use bruh_desktop::Desktop;
use bruh_desktop::backend::Screen;
use bruh_desktop::x11::X11;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

fn ctx() -> ToolCtx {
    ToolCtx {
        cwd: std::path::PathBuf::from("."),
    }
}

/// Everything the backend shells out to, plus the oracle.
///
/// A missing tool is a skip when someone runs this by hand and a **failure**
/// under `tests/x11.sh`, which installs all of them: there, absence means the
/// script is wrong, and a test that reports `ok` after testing nothing is worse
/// than no test.
async fn tools_present() -> bool {
    let strict = std::env::var_os("BRUH_X11_STRICT").is_some();
    for tool in ["xev", "xdotool", "import", "xrandr"] {
        let missing = Command::new("sh")
            .arg("-c")
            .arg(format!("command -v {tool}"))
            .stdout(Stdio::null())
            .status()
            .await
            .map(|s| !s.success())
            .unwrap_or(true);
        if missing {
            assert!(!strict, "no {tool} on PATH, but BRUH_X11_STRICT is set");
            eprintln!("no {tool} on PATH — see tests/x11.sh");
            return false;
        }
    }
    true
}

/// `xev`, with its events on a channel.
///
/// It is the oracle rather than a convenience: `-name` gives it a title our own
/// window list can find, `-geometry` gives it a known size, and every line it
/// prints is something the X server actually delivered.
struct Probe {
    _child: Child,
    events: mpsc::UnboundedReceiver<String>,
}

impl Probe {
    async fn start(name: &str, geometry: &str) -> Probe {
        let mut child = Command::new("xev")
            .args(["-name", name, "-geometry", geometry])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("xev should start");
        let stdout = child.stdout.take().expect("piped");
        let (tx, events) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        // Give it time to map its window before anyone looks for it.
        tokio::time::sleep(Duration::from_millis(700)).await;
        Probe {
            _child: child,
            events,
        }
    }

    /// Everything received so far, cleared.
    fn drain(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(line) = self.events.try_recv() {
            out.push(line);
        }
        out
    }

    /// Where xev says an event happened: window-relative, and absolute.
    ///
    /// Both, because they answer different questions. If the absolute pair is
    /// where the tool said it clicked, the pointer arithmetic is right and any
    /// difference is in what the window's rectangle claims. If it is not, the
    /// arithmetic is wrong.
    fn point_of(lines: &[String], kind: &str) -> Option<((i32, i32), (i32, i32))> {
        let start = lines.iter().position(|l| l.starts_with(kind))?;
        lines[start..(start + 6).min(lines.len())]
            .iter()
            .find_map(|l| parse_points(l))
    }
}

/// A ButtonPress block from xev looks like:
///
/// ```text
/// ButtonPress event, serial 34, synthetic NO, window 0x600001,
///     root 0x1e6, subw 0x0, time 12345, (37,42), root:(87,92),
///     state 0x0, button 1, same_screen YES
/// ```
///
/// The bare pair is relative to xev's own window; the `root:` pair is the
/// screen.
fn parse_points(line: &str) -> Option<((i32, i32), (i32, i32))> {
    let line = line.trim();
    if !line.starts_with("root 0x") {
        return None;
    }
    let (before, after) = line.split_once("root:")?;
    Some((pair(before)?, pair(after)?))
}

/// The keysym name from an xev key line, which is inside the parentheses:
/// `state 0x0, keycode 43 (keysym 0x68, h), same_screen YES,`
fn keysym_of(line: &str) -> Option<String> {
    let after = line.split("keysym ").nth(1)?;
    let (_code, rest) = after.split_once(',')?;
    let name = rest.split(')').next()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The first `(x,y)` in a fragment.
fn pair(text: &str) -> Option<(i32, i32)> {
    let open = text.find('(')?;
    let close = text[open..].find(')')? + open;
    let (x, y) = text[open + 1..close].split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

/// The mapping a screenshot states, as numbers.
///
/// Two forms, because the tool is terse when there is nothing to convert:
///
/// ```text
/// image 400x300 is the logical size — image + (82, 100) = screen
/// image 494x1280 covers logical 526x1362 at 3944,68 — image x 1.065 + (3944, 68) = screen
/// ```
///
/// A window smaller than the image budget is sent at its logical size, so the
/// factor is exactly 1 and the tool does not print one. Reading only the second
/// form would make this test pass on scaled windows and fail on the common case.
fn read_mapping(text: &str) -> (f64, i32, i32) {
    let factor = match text.split("image x ").nth(1) {
        Some(rest) => rest
            .split(' ')
            .next()
            .and_then(|n| n.parse::<f64>().ok())
            .unwrap_or_else(|| panic!("unreadable factor in: {text}")),
        None => {
            assert!(
                text.contains("is the logical size"),
                "neither mapping form in: {text}"
            );
            1.0
        }
    };
    let at = text
        .split(" + (")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .unwrap_or_else(|| panic!("no origin in: {text}"));
    let (ox, oy) = at.split_once(',').expect("origin pair");
    (
        factor,
        ox.trim().parse().expect("origin x"),
        oy.trim().parse().expect("origin y"),
    )
}

async fn ok(tool: &Desktop, args: serde_json::Value) -> String {
    match tool.run(args.clone(), &ctx()).await {
        ToolOut::Done(d) => {
            assert!(!d.is_error, "{args}\n{}", d.text);
            d.text
        }
        ToolOut::Deferred(_) => panic!("deferred"),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs an X display; see tests/x11.sh"]
async fn x11_input_lands_where_the_mapping_says() {
    if std::env::var_os("DISPLAY").is_none() {
        assert!(
            std::env::var_os("BRUH_X11_STRICT").is_none(),
            "no DISPLAY, but BRUH_X11_STRICT is set"
        );
        eprintln!("no DISPLAY — skipping");
        return;
    }
    if !tools_present().await {
        return;
    }

    let x11 = X11::detect().await.expect("an X display we can drive");

    // The screen, as X reports it.
    let outputs = x11.outputs().await.expect("outputs");
    assert!(!outputs.is_empty(), "an X display has at least one screen");
    eprintln!(
        "display {} — {}",
        std::env::var("DISPLAY").unwrap_or_default(),
        outputs
            .iter()
            .map(|o| format!("{} {}x{}", o.name, o.rect.width, o.rect.height))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let mut probe = Probe::start("bruh-x11-probe", "400x300+80+60").await;

    let desktop = Desktop::with(Box::new(X11::detect().await.unwrap()));

    // Our own window list has to be able to find it, by title.
    let listed = ok(&desktop, json!({ "action": "windows" })).await;
    assert!(
        listed.contains("bruh-x11-probe"),
        "the window list does not contain the probe:\n{listed}"
    );

    // A screenshot states its own mapping.
    let shot = ok(
        &desktop,
        json!({ "action": "screenshot", "window": "bruh-x11-probe" }),
    )
    .await;
    let (fx, ox, oy) = read_mapping(&shot);
    eprintln!("{}", shot.lines().next().unwrap_or(""));

    // Moving the pointer: X will say where it is, which is the one thing sway
    // could not do.
    probe.drain();
    ok(
        &desktop,
        json!({ "action": "mouse_move", "window": "bruh-x11-probe",
                "coordinate": [200, 150] }),
    )
    .await;
    let (px, py) = x11.cursor().await.expect("X reports the pointer position");
    let want = (
        ox + (200.0 * fx).round() as i32,
        oy + (150.0 * fx).round() as i32,
    );
    assert!(
        (px - want.0).abs() <= 1 && (py - want.1).abs() <= 1,
        "asked for image (200, 150), which the mapping makes screen {want:?}, \
         but the pointer is at ({px}, {py})"
    );
    eprintln!("the pointer went to the stated screen point: ({px}, {py})");

    // A click, and xev's own account of where it landed.
    probe.drain();
    ok(
        &desktop,
        json!({ "action": "left_click", "window": "bruh-x11-probe",
                "coordinate": [200, 150] }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let events = probe.drain();
    assert!(
        events.iter().any(|l| l.starts_with("ButtonPress")),
        "xev saw no button press. It saw:\n{}",
        events.join("\n")
    );
    let (in_window, on_screen) = Probe::point_of(&events, "ButtonPress")
        .unwrap_or_else(|| panic!("no coordinates in:\n{}", events.join("\n")));
    // The mapping said this image point is that screen point. xev is the
    // independent witness that it is where the click actually happened.
    let want_screen = (
        ox + (200.0 * fx).round() as i32,
        oy + (150.0 * fx).round() as i32,
    );
    assert!(
        (on_screen.0 - want_screen.0).abs() <= 1 && (on_screen.1 - want_screen.1).abs() <= 1,
        "the mapping says image (200, 150) is screen {want_screen:?}; xev received the \
         click at screen {on_screen:?}. The conversion is wrong."
    );
    eprintln!(
        "xev received the click at screen {on_screen:?}, {in_window:?} inside its own window \
         — the mapping said {want_screen:?}"
    );

    // A drag, which X can do and Wayland could not. The proof is motion
    // *between* the press and the release: a press and a release at one point
    // is what a broken drag looks like.
    probe.drain();
    ok(
        &desktop,
        json!({ "action": "left_click_drag", "window": "bruh-x11-probe",
                "coordinate": [100, 100], "to_x": 300, "to_y": 200 }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let events = probe.drain();
    let presses = events
        .iter()
        .filter(|l| l.starts_with("ButtonPress"))
        .count();
    let releases = events
        .iter()
        .filter(|l| l.starts_with("ButtonRelease"))
        .count();
    let motions = events
        .iter()
        .filter(|l| l.starts_with("MotionNotify"))
        .count();
    assert_eq!(presses, 1, "one press:\n{}", events.join("\n"));
    assert_eq!(releases, 1, "one release");
    assert!(
        motions >= 2,
        "a drag with {motions} motion events is a click with extra steps"
    );
    let (_, down) = Probe::point_of(&events, "ButtonPress").expect("press point");
    let (_, up) = Probe::point_of(&events, "ButtonRelease").expect("release point");
    assert!(
        (up.0 - down.0).abs() > 100 && (up.1 - down.1).abs() > 50,
        "pressed at {down:?} and released at {up:?} — that is not a drag"
    );
    eprintln!("dragged from {down:?} to {up:?} with {motions} motion events");

    // Typing. The window has to be focused first, and the tool says so rather
    // than typing into whatever had the keyboard.
    probe.drain();
    let attempt = match desktop
        .run(
            json!({ "action": "type", "window": "bruh-x11-probe", "text": "hi" }),
            &ctx(),
        )
        .await
    {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("deferred"),
    };
    if attempt.is_error {
        assert!(
            attempt.text.contains("not focused"),
            "the only reason to refuse typing here is focus: {}",
            attempt.text
        );
        eprintln!("typing into an unfocused window was refused, as it should be");
    } else {
        // The window manager had already focused it, so that call typed. Which
        // is fine, but it means the events below must be the second call's
        // alone — an assertion on a count of four would otherwise "pass" on
        // text that was typed twice.
        eprintln!("the probe was already focused, so that call typed; discarding its events");
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    probe.drain();
    ok(
        &desktop,
        json!({ "action": "type", "window": "bruh-x11-probe",
                "text": "hi", "focus": true }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let events = probe.drain();
    // The keysyms, in order. A count alone would pass if every character were
    // typed twice, which is exactly the sort of thing that turns into
    // "the agent typed hhii" three benchmark tasks later.
    let typed: Vec<String> = events
        .iter()
        .enumerate()
        .filter(|(_, l)| l.starts_with("KeyPress"))
        .filter_map(|(i, _)| {
            events[i..(i + 6).min(events.len())]
                .iter()
                .find_map(|l| keysym_of(l))
        })
        .collect();
    assert_eq!(
        typed,
        vec!["h".to_string(), "i".to_string()],
        "typing \"hi\" should be exactly h then i, once each. xev saw:\n{}",
        events.join("\n")
    );
    eprintln!("xev received exactly the two characters, in order: {typed:?}");

    // And the pointer position action, which is a refusal on sway and a number
    // here — the same surface, a different answer.
    let said = ok(&desktop, json!({ "action": "cursor_position" })).await;
    assert!(said.contains("the pointer is at"), "{said}");
    eprintln!("{said}");
}
