//! Live ownership through the shipped terminal frontend. File latches, rather
//! than delays, keep the source and destination tool turns independently held.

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

fn next_live(pty: &mut crate::harness::Pty) {
    command(pty, ":live");
    pty.until_volatile(|vt| vt.screen().contains("Live sessions"));
    pty.send(key::DOWN);
    pty.send(key::ENTER);
}

#[test]
fn fork_accepts_a_thought_while_source_tool_is_held_then_live_returns_to_its_finished_answer() {
    let root = Session::directory();
    let script = serde_json::json!({"steps": [
        {"calls": [held_call("source-tool", &root, "source")]},
        {"text": "fork-response-token"},
        {"text": "source-response-token"}
    ]})
    .to_string();
    // Deliberately persistence-free: forking must not force the source to
    // acquire a writer before it can capture its committed publication.
    let mut pty = Session::new(&script).no_context().size(130, 32).start();
    command(&mut pty, "source thought");
    pty.until_volatile(|vt| root.join("source.pid").exists() && vt.status().contains("TOOLCLL"));
    let source = pid(&root, "source");
    command(&mut pty, ":fork");
    pty.until(|vt| vt.screen().contains("Fork ready") && vt.status().contains("WAITING"));
    assert!(
        alive(source),
        "forking cancelled the source's foreground tool"
    );
    assert!(!root.join("source.release").exists());
    command(&mut pty, "alternative thought");
    pty.until(|vt| {
        vt.transcript().join("\n").contains("fork-response-token")
            && vt.status().contains("WAITING")
    });
    assert!(
        alive(source),
        "fork completed only after cancelling the source"
    );
    assert!(
        !pty.vt
            .transcript()
            .join("\n")
            .contains("source-response-token")
    );
    std::fs::write(root.join("source.release"), "release").unwrap();
    pty.until(|vt| vt.screen().contains("0 working in background"));
    next_live(&mut pty);
    pty.until(|vt| {
        vt.transcript().join("\n").contains("source-response-token")
            && vt.status().contains("WAITING")
    });
    let source_view = pty.vt.transcript().join("\n");
    assert!(
        !source_view.contains("fork-response-token"),
        "fork output leaked into source: {source_view}"
    );
    assert!(
        !source_view.contains("alternative thought"),
        "fork input entered source: {source_view}"
    );
    next_live(&mut pty);
    pty.until(|vt| vt.transcript().join("\n").contains("fork-response-token"));
    command(&mut pty, ":quit");
    assert!(pty.wait_for_exit(Duration::from_secs(15)).success());
    assert!(!alive(source));
}

#[test]
#[cfg(target_os = "linux")]
fn fork_shortcuts_preserve_drafts_stop_only_selected_tool_and_quit_reaps_the_source() {
    let root = Session::directory();
    let script = serde_json::json!({"steps": [
        {"calls": [held_call("source-tool", &root, "source")]},
        {"calls": [held_call("branch-tool", &root, "branch")]}
    ]})
    .to_string();
    let mut pty = Session::new(&script).no_context().size(130, 32).start();
    command(&mut pty, "source thought");
    pty.until_volatile(|vt| root.join("source.pid").exists() && vt.status().contains("TOOLCLL"));
    let source = pid(&root, "source");
    pty.type_text("source unsent draft");
    pty.send(b"\x06"); // Ctrl-F forks without consuming the source composer.
    pty.until(|vt| vt.screen().contains("Fork ready") && vt.typed().is_empty());
    command(&mut pty, "branch thought");
    pty.until_volatile(|vt| root.join("branch.pid").exists() && vt.status().contains("TOOLCLL"));
    let branch = pid(&root, "branch");
    pty.send(key::ESC);
    // A killed child can remain a Tokio-owned zombie until runtime teardown;
    // it cannot execute side effects. Quit below must reap it as well.
    let stopped = || {
        std::fs::read_to_string(format!("/proc/{branch}/stat")).map_or(true, |stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, fields)| fields.trim_start().starts_with('Z'))
        })
    };
    pty.until(|vt| vt.status().contains("WAITING") && stopped());
    assert!(stopped(), "Stop did not terminate the selected fork's tool");
    assert!(alive(source), "Stop escaped the selected session");
    pty.type_text("branch unsent draft");
    pty.send(key::CTRL_G); // Opens the live picker without consuming a draft.
    pty.until_volatile(|vt| vt.screen().contains("Live sessions"));
    pty.send(key::DOWN);
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.typed() == "source unsent draft" && vt.status().contains("TOOLCLL"));
    pty.send(key::CTRL_G);
    pty.until_volatile(|vt| vt.screen().contains("Live sessions"));
    pty.send(key::DOWN);
    pty.send(key::ENTER);
    pty.until(|vt| vt.typed() == "branch unsent draft" && vt.status().contains("WAITING"));
    pty.send(key::CTRL_C); // Clear the fork draft, not the source's turn.
    command(&mut pty, ":quit");
    assert!(pty.wait_for_exit(Duration::from_secs(15)).success());
    assert!(!alive(source), "quit leaked the nonselected source tool");
    assert!(!alive(branch));
    assert!(!root.join("source.release").exists());
}
