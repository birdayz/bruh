//! bruh ending — by a signal, or killed outright — takes what it started with
//! it. Each case runs the real binary with a scripted model that starts a
//! background command in its own process group (so the terminal's signals
//! never reach it), then ends bruh and looks for that group.
#![cfg(unix)]

mod harness;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Run {
    child: Child,
    dir: tempfile::TempDir,
    pgid: i32,
}

fn group_exists(pgid: i32) -> bool {
    unsafe { libc::kill(-pgid, 0) == 0 }
}

fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn marker(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

/// A script whose first turn leaves `sleep 300` running in the background,
/// its group id and TERM trap writing into `dir`.
fn background_script(dir: &Path) -> String {
    let pgid = marker(dir, "pgid");
    let termed = marker(dir, "termed");
    let command = format!(
        "trap 'touch \"{}\"; exit 143' TERM; sleep 300 & echo $$ > \"{p}.tmp\"; mv \"{p}.tmp\" \"{p}\"; wait",
        termed.display(),
        p = pgid.display(),
    );
    let script = serde_json::json!({ "steps": [
        { "calls": [{ "id": "b1", "name": "bash",
            "args": serde_json::json!({ "command": command, "background": true }).to_string() }] },
        { "text": "started" },
    ]});
    script.to_string()
}

fn read_pgid(dir: &Path) -> i32 {
    let pgid = marker(dir, "pgid");
    wait_until(
        "the background command started",
        Duration::from_secs(30),
        || pgid.exists(),
    );
    std::fs::read_to_string(&pgid)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// A plain-mode session whose first turn leaves `sleep 300` running in the
/// background, waiting at the prompt for more.
fn start() -> Run {
    let dir = tempfile::tempdir().unwrap();
    let script_path = dir.path().join("script.json");
    std::fs::write(&script_path, background_script(dir.path())).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-session",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
        ])
        .env(bruh_core::mock::SCRIPT_ENV, &script_path)
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
    let pgid = read_pgid(dir.path());
    assert!(group_exists(pgid));
    Run { child, dir, pgid }
}

impl Run {
    fn signal(&self, signal: i32) {
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
    }

    fn exit(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "bruh did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn termed(&self) -> bool {
        marker(self.dir.path(), "termed").exists()
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if group_exists(self.pgid) {
            unsafe { libc::kill(-self.pgid, libc::SIGKILL) };
        }
    }
}

/// A handled signal: the same graceful teardown as quitting, then the status
/// a shell reports for that signal. Nothing is left once bruh has exited.
fn ends_gracefully_on(signal: i32) {
    let mut run = start();
    run.signal(signal);
    let status = run.exit();
    assert_eq!(status.code(), Some(128 + signal), "{status:?}");
    assert!(
        !group_exists(run.pgid),
        "the background command outlived bruh"
    );
    assert!(
        run.termed(),
        "the background command was never asked to stop"
    );
}

#[test]
fn sigterm_runs_the_teardown_and_leaves_no_orphan() {
    ends_gracefully_on(libc::SIGTERM);
}

#[test]
fn a_closed_terminal_runs_the_teardown_and_leaves_no_orphan() {
    ends_gracefully_on(libc::SIGHUP);
}

#[test]
fn ctrl_c_runs_the_teardown_and_leaves_no_orphan() {
    ends_gracefully_on(libc::SIGINT);
}

#[test]
fn sigquit_runs_the_teardown_and_leaves_no_orphan() {
    ends_gracefully_on(libc::SIGQUIT);
}

/// Nothing in bruh runs after SIGKILL. The reaper it left outside its own
/// process group notices the pipe close and ends what was still owned.
#[test]
fn sigkill_of_bruh_still_ends_its_background_commands() {
    let mut run = start();
    run.signal(libc::SIGKILL);
    let status = run.exit();
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(libc::SIGKILL)
    );
    wait_until(
        "the reaper ended the orphan",
        Duration::from_secs(10),
        || !group_exists(run.pgid),
    );
    assert!(run.termed(), "the reaper killed without asking first");
}

/// Quitting normally: the background command gets its grace too.
#[test]
fn end_of_input_ends_background_commands_gracefully() {
    let mut run = start();
    drop(run.child.stdin.take());
    let status = run.exit();
    assert!(status.success(), "{status:?}");
    assert!(!group_exists(run.pgid));
    assert!(run.termed());
}

/// The full-screen frontend, on a real terminal that is then closed — the
/// kernel's hangup, not one sent by hand.
#[test]
fn closing_the_tuis_terminal_leaves_no_orphan() {
    let scratch = harness::Session::directory();
    std::fs::create_dir_all(&scratch).unwrap();
    for stale in ["pgid", "termed"] {
        let _ = std::fs::remove_file(scratch.join(stale));
    }
    let mut pty = harness::Session::new(&background_script(&scratch)).start();
    pty.type_text("go");
    pty.send(harness::key::ENTER);
    let pgid = read_pgid(&scratch);
    assert!(group_exists(pgid));
    let status = pty.hang_up();
    assert_eq!(status.code(), Some(128 + libc::SIGHUP), "{status:?}");
    assert!(
        !group_exists(pgid),
        "the background command outlived the terminal"
    );
    assert!(marker(&scratch, "termed").exists());
}
