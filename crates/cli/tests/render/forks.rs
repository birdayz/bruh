//! Fork and open through the shipped terminal. File latches let us exercise a
//! running source without racing its tool against terminal input.

use crate::harness::{Session, key};
use std::path::Path;
use std::time::Duration;

fn held_call(id: &str, root: &Path, owner: &str) -> serde_json::Value {
    let command = format!(
        "printf '%s' $$ > '{root}/{owner}.pid'; while [ ! -f '{root}/{owner}.release' ]; do sleep 0.02; done; printf 'released-{owner}'",
        root = root.display(),
    );
    serde_json::json!({"id": id, "name": "bash", "args": serde_json::json!({"command": command}).to_string()})
}

/// The held command's pid. The shell creates the file before `printf` writes
/// it, so an empty read means "not yet", not a missing pid.
fn pid(root: &Path, owner: &str) -> i32 {
    let path = root.join(format!("{owner}.pid"));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(pid) = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .trim()
            .parse()
        {
            return pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no pid in {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn command(pty: &mut crate::harness::Pty, command: &str) {
    pty.type_text(command);
    pty.send(key::ENTER);
}

fn pick(pty: &mut crate::harness::Pty, name: &str) {
    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| vt.screen().contains("Resume session") && vt.screen().contains(name));
    pty.type_text(&format!("/{name}"));
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains('❯') && row.contains(name))
    });
    pty.send(key::ENTER);
}

#[test]
fn fork_opens_a_saved_session_without_stopping_the_source() {
    let root = Session::directory();
    let script = serde_json::json!({"steps": [
        {"calls": [held_call("source-tool", &root, "source")]},
        {"calls": [held_call("fork-tool", &root, "branch")]},
        {"text": "source answer"},
        {"text": "alternative answer"}
    ]})
    .to_string();
    // A named journal outside the normal session directory still belongs in
    // the socket catalog while it is hosted.
    let mut pty = Session::new(&script)
        .journal(root.join("source.jsonl"))
        .no_context()
        .size(130, 32)
        .start();
    command(&mut pty, ":name source-root");
    pty.until_volatile(|vt| vt.status().contains("source-root"));
    command(&mut pty, "source thought");
    pty.until_volatile(|vt| root.join("source.pid").exists() && vt.status().contains("TOOLCLL"));
    let source = pid(&root, "source");
    pty.type_text("source unsent draft");
    pty.send(key::CTRL_F);
    pty.until(|vt| {
        vt.transcript().join("\n").contains("fork-")
            && vt.typed().is_empty()
            && vt.status().contains("WAITING")
    });
    assert!(alive(source), "forking stopped the source's tool");
    assert!(pty.vt.transcript().join("\n").contains("source thought"));
    command(&mut pty, ":name branch-root");
    pty.until_volatile(|vt| vt.status().contains("branch-root"));
    command(&mut pty, "alternative thought");
    pty.until_volatile(|vt| root.join("branch.pid").exists() && vt.status().contains("TOOLCLL"));
    let branch = pid(&root, "branch");
    assert!(alive(source));
    assert!(
        !pty.vt
            .transcript()
            .join("\n")
            .contains("source unsent draft")
    );
    pty.type_text("branch unsent draft");
    std::fs::write(root.join("source.release"), "release").unwrap();

    pick(&mut pty, "source-root");
    pty.until(|vt| {
        vt.typed() == "source unsent draft"
            && vt.transcript().join("\n").contains("source answer")
            && vt.status().contains("WAITING")
    });
    assert!(
        alive(branch),
        "returning to the source stopped the fork's tool"
    );
    let transcript = pty.vt.transcript().join("\n");
    assert!(!transcript.contains("alternative thought"), "{transcript}");
    assert!(!transcript.contains("branch unsent draft"), "{transcript}");
    pick(&mut pty, "branch-root");
    pty.until(|vt| vt.typed() == "branch unsent draft" && vt.status().contains("TOOLCLL"));
    std::fs::write(root.join("branch.release"), "release").unwrap();
    pty.until(|vt| {
        vt.typed() == "branch unsent draft"
            && vt.transcript().join("\n").contains("alternative answer")
            && vt.status().contains("WAITING")
    });
    pty.send(key::CTRL_C);
    command(&mut pty, ":quit");
    assert!(pty.wait_for_exit(Duration::from_secs(15)).success());
}

#[test]
fn a_fork_can_return_to_an_unwritten_external_source_with_its_draft() {
    let root = Session::directory();
    let source = root.join("deferred-source.jsonl");
    let mut pty = Session::new(r#"{"steps":[]}"#)
        .journal(source.clone())
        .no_context()
        .size(130, 32)
        .start();
    assert!(!source.exists());
    pty.type_text("draft before the first turn");
    pty.send(key::CTRL_F);
    pty.until(|vt| vt.transcript().join("\n").contains("fork-") && vt.typed().is_empty());
    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| {
        vt.screen().contains("Resume session")
            && vt
                .rows()
                .iter()
                .any(|row| row.contains('❯') && row.contains("fork-"))
    });
    pty.send(key::DOWN);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains('❯') && row.contains("deferred-source.jsonl"))
    });
    pty.send(key::ENTER);
    pty.until(|vt| vt.typed() == "draft before the first turn");
    assert!(
        !source.exists(),
        "returning to the source created a journal"
    );
    pty.send(key::CTRL_C);
    command(&mut pty, ":quit");
    assert!(pty.wait_for_exit(Duration::from_secs(15)).success());
}

#[test]
fn ephemeral_resumed_source_is_not_selectable_from_its_fork() {
    let mut pty = Session::new(r#"{"steps":[]}"#)
        .resume(vec![bruh_core::Item::user("saved thought")])
        .no_context()
        .size(130, 32)
        .start();
    command(&mut pty, ":fork");
    pty.until(|vt| vt.transcript().join("\n").contains("fork-") && vt.status().contains("WAITING"));
    pty.send(key::CTRL_S);
    pty.until(|vt| vt.screen().contains("Resume session") && vt.screen().contains("fork-"));
    assert!(
        !pty.vt.screen().contains("resume.jsonl"),
        "picker offered a read-only source"
    );
    pty.send(key::ESC);
    pty.until_volatile(|vt| vt.prompt().is_some());
    command(&mut pty, ":quit");
    assert!(pty.wait_for_exit(Duration::from_secs(15)).success());
}

#[test]
fn quitting_embedded_host_reaps_an_unwatched_source() {
    let root = Session::directory();
    let script = serde_json::json!({"steps": [
        {"calls": [held_call("source-tool", &root, "source")]}
    ]})
    .to_string();
    // The source is not persisted; the fork still captures its history.
    let mut pty = Session::new(&script).no_context().size(130, 32).start();
    command(&mut pty, "source thought");
    pty.until_volatile(|vt| root.join("source.pid").exists() && vt.status().contains("TOOLCLL"));
    let source = pid(&root, "source");
    command(&mut pty, ":fork");
    pty.until(|vt| vt.transcript().join("\n").contains("fork-") && vt.status().contains("WAITING"));
    assert!(alive(source));
    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| {
        vt.screen().contains("Resume session") && vt.screen().contains("fork-")
    });
    pty.send(key::ESC);
    pty.until_volatile(|vt| vt.prompt().is_some());
    command(&mut pty, ":quit");
    assert!(pty.wait_for_exit(Duration::from_secs(15)).success());
    assert!(!alive(source), "quit leaked the unwatched source tool");
}
