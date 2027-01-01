//! The full-screen renderer (`bruh --fullscreen`), end to end on a pty.

#![cfg(unix)]

mod harness;

use std::time::Duration;

use harness::{Session, key, says};
use serde_json::json;

const WAIT: Duration = Duration::from_secs(60);

#[test]
fn dumb_terminal_stays_inline_even_when_fullscreen_is_requested() {
    let mut pty = Session::new(&says("ok"))
        .term("dumb")
        .config("tui:\n  renderer: fullscreen\n")
        .start_fullscreen_unready();
    pty.until_within(WAIT, |vt| vt.prompt().is_some());
    assert!(!pty.written().contains("\x1b[?1049h"));
    pty.send(key::CTRL_D);
    assert!(pty.wait_for_exit(WAIT).success());
}

/// A conversation whose script asks for the vault once `ask-now` exists.
fn asks_to_unlock() -> Session {
    let source = r#"
import { existsSync } from 'node:fs';
while (!existsSync('ask-now')) await sleep(20);
try { await secrets.unlock({ vault: 'bw', reason: 'fixture reason' }); return 'unlocked'; }
catch (error) { return 'refused: ' + error.message; }
"#;
    let script = json!({
        "window": 200000,
        "steps": [
            { "calls": [{
                "id": "c1",
                "name": "script",
                "args": json!({ "source": source }).to_string(),
            }] },
            { "text": "The vault question is settled." }
        ]
    });
    Session::new(&script.to_string()).config(
        "secrets:\n  vaults:\n    bw:\n      type: bitwarden\n      server: https://vault.example.org\n      email: alice@example.org\n",
    )
}

#[test]
fn fullscreen_asks_for_a_locked_vault_by_itself_and_keeps_the_draft() {
    let mut pty = asks_to_unlock().start_fullscreen();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.type_text("my draft");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("my draft"));
    // It waits for the panel that is open.
    pty.send(b"\x1bOP");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("Keys"));
    std::fs::write(Session::directory().join("ask-now"), "").unwrap();
    pty.pump_for(Duration::from_millis(500));
    assert!(pty.vt.screen().contains("Keys"));
    pty.send(key::ESC);
    pty.until_volatile_within(WAIT, |vt| {
        vt.screen().contains("fixture reason") && vt.screen().contains("Enter unlock")
    });
    // A click beside the prompt does not answer it.
    pty.send(b"\x1b[<0;1;1M\x1b[<0;1;1m");
    pty.type_text("hunter2");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("•••••••"));
    assert!(!pty.vt.screen().contains("hunter2"));
    pty.send(key::ESC);
    pty.until_volatile_within(WAIT, |vt| {
        vt.screen().contains("The vault question is settled.")
            && vt.screen().contains("my draft")
            && !vt.screen().contains("Unlock vault")
    });
    assert!(!pty.vt.screen().contains("hunter2"));
}

#[test]
fn fullscreen_opens_the_secrets_panel() {
    let mut pty = asks_to_unlock().start_fullscreen();
    pty.type_text(":secrets");
    pty.send(key::ENTER);
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("LOCKED"));
    // A pasted password is masked like a typed one.
    pty.type_text("u");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("Unlock vault bw"));
    pty.send(b"\x1b[200~pasted\x1b[201~");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("••••••"));
    assert!(!pty.vt.screen().contains("pasted"));
}

#[test]
fn fullscreen_keeps_what_is_typed_before_the_first_frame() {
    let mut pty = Session::new(&says("ok")).start_fullscreen_unready();
    pty.type_text("typed early");
    pty.until_volatile_within(WAIT, |vt| {
        vt.screen().contains("typed early") && vt.screen().contains("mock-1")
    });
}

// Use a PATH-local Wayland helper, never the desktop's clipboard.
#[cfg(target_os = "linux")]
#[test]
fn fullscreen_reports_copy_and_finishes_it_before_quit_or_browser_handoff() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Session::directory();
    std::fs::create_dir_all(&dir).unwrap();
    let helper = dir.join("wl-copy");
    std::fs::write(
        &helper,
        "#!/bin/sh\nsleep 0.15\ncat > \"$HOME/copied\"\ntest ! -f \"$HOME/fail\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("PATH={}:/usr/bin:/bin", dir.display());
    let start = |remote| {
        let mut pty = Session::new(&says("answer"))
            .wrapped(&[
                "env",
                "-u",
                "SSH_TTY",
                "-u",
                "SSH_CLIENT",
                "-u",
                "SSH_CONNECTION",
                "WAYLAND_DISPLAY=test",
                "BRUH_FIREFOX=/bin/false",
                &path,
                if remote {
                    "SSH_TTY=/dev/pts/1"
                } else {
                    "DISPLAY=:0"
                },
            ])
            .start_fullscreen();
        pty.type_text("question");
        pty.send(key::ENTER);
        pty.until_volatile_within(WAIT, |vt| vt.screen().contains("1 step"));
        pty
    };
    let copied = dir.join("copied");
    let verify = || {
        assert_eq!(std::fs::read_to_string(&copied).unwrap(), "question");
        std::fs::remove_file(&copied).unwrap();
    };
    // Tab g y copies the first block.
    let mut pty = start(false);
    pty.send(b"\tgy");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("copied 8 chars"));
    verify();
    pty.send(b"y\x04");
    pty.wait_for_exit(WAIT);
    verify();

    // Require the frontend, not just the helper, to complete before the
    // browser takes over: a failed helper must trigger the OSC 52 fallback.
    std::fs::write(dir.join("fail"), "").unwrap();
    let mut pty = start(false);
    pty.send(b"\tgy\x0e");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("Esc/Ctrl-N"));
    verify();
    let output = pty.written();
    let request = output
        .find("\x1b]52;c;cXVlc3Rpb24")
        .expect("OSC 52 question");
    let probe = output.find("\x1b_Gi=31").expect("graphics query");
    assert!(request < probe);
    drop(pty);

    let mut pty = start(true);
    pty.send(b"\tgy");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("copy requested (OSC 52)"));
    assert!(!pty.vt.screen().contains("copied 8 chars"));
    assert!(!copied.exists());
}

#[test]
fn fullscreen_names_the_window_after_the_session_and_gives_it_back() {
    let mut pty = Session::new(&says("ok")).session().start_fullscreen();
    pty.type_text("hello");
    pty.send(key::ENTER);
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("1 step"));
    pty.type_text(":name harbour work");
    pty.send(key::ENTER);
    pty.until_volatile_within(WAIT, |vt| {
        vt.titles
            .last()
            .is_some_and(|title| title == "harbour work - bruh")
    });
    pty.send(key::CTRL_D);
    pty.wait_for_exit(WAIT);
    assert!(pty.written().contains("\u{1b}[23;2t"));
}

#[test]
fn fullscreen_paints_over_what_another_program_wrote() {
    let mut pty = Session::new(&says("ok")).start_fullscreen();
    for redraw in [&b"\x0c"[..], b":redraw\r"] {
        pty.vt.feed(b"\x1b7\x1b[2;3HFOREIGN\x1b8");
        assert!(pty.vt.screen().contains("FOREIGN"));
        pty.send(redraw);
        pty.until_volatile_within(WAIT, |vt| {
            !vt.screen().contains("FOREIGN") && vt.screen().contains("Message bruh")
        });
    }
}

#[test]
fn fullscreen_does_not_type_a_late_background_reply() {
    let mut pty = Session::new(&says("ok")).start_fullscreen();
    pty.send(b"\x1b]11;rgb:1e1e/2020/2a2a\x1b\\");
    pty.type_text("after");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("after"));
    assert!(!pty.vt.screen().contains("11;"));
}

#[test]
fn fullscreen_shows_background_tasks_and_what_waits_for_the_turn() {
    let hold = "while [ ! -e release ]; do sleep 0.02; done";
    let call = |id: &str, args: serde_json::Value| json!({ "calls": [{ "id": id, "name": "bash", "args": args.to_string() }] });
    let script = json!({ "steps": [
        call("c1", json!({ "command": hold, "background": true })),
        call("c2", json!({ "command": format!("touch held; {hold}") })),
        { "text": "first answer" },
        { "text": "second answer" },
        { "text": "third answer" }
    ] });
    let mut pty = Session::new(&script.to_string())
        .size(120, 30)
        .start_fullscreen();
    pty.type_text("go");
    pty.send(key::ENTER);
    let held = Session::directory().join("held");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("1 bg") && held.exists());
    pty.type_text("and then this");
    pty.send(key::ENTER);
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("⇢ and then this"));
    std::fs::write(Session::directory().join("release"), "").unwrap();
    pty.until_volatile_within(WAIT, |vt| {
        vt.screen().contains("first answer")
            && !vt.screen().contains('⇢')
            && !vt.screen().contains("1 bg")
    });
}

#[test]
fn fullscreen_shows_an_agent_at_work() {
    let spawn = json!({ "source": "agents.spawn({name:'helper', task:'hold on'});" });
    let hold = json!({ "command": "while [ ! -e release ]; do sleep 0.02; done" });
    let script = json!({ "steps": [
        { "calls": [{ "id": "c1", "name": "script", "args": spawn.to_string() }] },
        { "text": "Root parked." },
        { "text": "Root heard it." },
        { "agent": "helper", "calls": [{ "id": "h1", "name": "bash", "args": hold.to_string() }] },
        { "agent": "helper", "text": "Released." }
    ] });
    let mut pty = Session::new(&script.to_string())
        .size(120, 30)
        .start_fullscreen();
    pty.type_text("delegate");
    pty.send(key::ENTER);
    // Its row above the composer, and its name in the bar below it.
    pty.until_volatile_within(WAIT, |vt| {
        let screen = vt.screen();
        let rows: Vec<&str> = screen.lines().filter(|l| l.contains("helper  ")).collect();
        screen.contains("Root parked.")
            && rows.iter().any(|row| row.contains("bash while"))
            && rows.iter().any(|row| row.contains("idle"))
    });
    std::fs::write(Session::directory().join("release"), "").unwrap();
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("Root heard it."));
}

#[test]
fn fullscreen_sends_to_the_child_selected_in_ctrl_t() {
    let spawn = json!({ "source": "agents.spawn({name:'helper'});" });
    let script = json!({ "steps": [
        { "calls": [{ "id": "c1", "name": "script", "args": spawn.to_string() }] },
        { "text": "Root parked." },
        { "agent": "helper", "text": "Child only answer." }
    ] });
    let mut pty = Session::new(&script.to_string())
        .size(120, 30)
        .start_fullscreen();
    pty.type_text("delegate");
    pty.send(key::ENTER);
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("Root parked."));
    pty.send(b"\x14");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("Enter view"));
    pty.send(key::DOWN);
    pty.send(key::ENTER);
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("⇄ viewing helper"));
    pty.type_text("private question");
    pty.send(key::ENTER);
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("Child only answer."));
    pty.type_text(":root");
    pty.send(key::ENTER);
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("Root parked."));
    assert!(!pty.vt.screen().contains("private question"));
    pty.type_text(":agent helper");
    pty.send(key::ENTER);
    pty.until_volatile_within(WAIT, |vt| {
        vt.screen().contains("private question") && vt.screen().contains("Child only answer.")
    });
}

#[test]
fn fullscreen_runs_a_plugins_command() {
    let mut pty = Session::new(&says("ok")).start_fullscreen();
    pty.type_text(":goal");
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains(":goal   Tab"));
    pty.send(key::ENTER);
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains("No goal"));
}
