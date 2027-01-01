//! The full-screen renderer (`bruh --fullscreen`), end to end on a pty.

#![cfg(unix)]

mod harness;

use std::time::Duration;

use harness::{Session, key};
use serde_json::json;

const WAIT: Duration = Duration::from_secs(60);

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
    std::fs::write(Session::directory().join("ask-now"), "").unwrap();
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
