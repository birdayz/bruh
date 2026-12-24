//! The in-process frontends as executors (RFC 0035): what quitting, a signal
//! or a crash leaves in the journal, and what opening it again does.
//!
//! The real binary against a scripted model whose first step runs a command
//! that never finishes, so there is always a turn to cut off.
#![cfg(unix)]

mod harness;

use bruh_core::durable::{Durable, Outcome};
use bruh_core::session_store::SessionStore;
use harness::daemon::Daemon;
use harness::{Pty, Session, key};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A first step that starts a command and never finishes, then an answer.
fn hanging() -> String {
    serde_json::json!({ "steps": [
        { "calls": [{ "id": "h1", "name": "bash",
            "args": serde_json::json!({ "command": "touch started; sleep 300" }).to_string() }] },
        { "text": "all done" },
    ]})
    .to_string()
}

/// `hanging`, and the command records which process runs it: its ancestry
/// up to the bruh that started it, in `who`.
fn hanging_traced() -> String {
    let command = "p=$$; for i in 1 2 3 4 5; do ps -o pid=,ppid=,command= -p $p >> who 2>&1; \
                   p=$(ps -o ppid= -p $p | tr -d ' '); [ -n \"$p\" ] || break; done; \
                   touch started; sleep 300";
    serde_json::json!({ "steps": [
        { "calls": [{ "id": "h1", "name": "bash",
            "args": serde_json::json!({ "command": command }).to_string() }] },
        { "text": "all done" },
    ]})
    .to_string()
}

/// Everything that says who ran the turn and who holds what, printed when a
/// quit beside a daemon did not ask (macOS CI: the TUI showed its input still
/// queued and quit without asking, although the command had started).
fn explain_beside_a_daemon(daemon: &Daemon, pty: &Pty) -> String {
    let dir = &daemon.dir;
    let mut out = format!(
        "--- TUI pid {}, daemon pid {} ---\n",
        pty.pid(),
        daemon.pid()
    );
    out += &format!(
        "--- who ran the command ---\n{}\n",
        std::fs::read_to_string(dir.join("who")).unwrap_or_else(|e| format!("(no who: {e})"))
    );
    let sessions = dir.join(".bruh/sessions");
    out += "--- sessions directory ---\n";
    for entry in walk(&sessions) {
        let meta = std::fs::metadata(&entry);
        out += &format!("{} {:?}\n", entry.display(), meta.map(|m| m.len()).ok());
        if entry.file_name().is_some_and(|n| n == ".working")
            || entry.extension().is_some_and(|x| x == "json")
        {
            out += &format!(
                "  {}\n",
                std::fs::read_to_string(&entry)
                    .unwrap_or_default()
                    .replace('\n', "\n  ")
            );
        }
        if entry.extension().is_some_and(|x| x == "jsonl") {
            out += &format!(
                "  leased by another writer: {}\n",
                bruh_session_store::leased(&entry)
            );
            match bruh_session_store::load_inactive(&entry) {
                Ok(loaded) => {
                    let fold = Durable::fold(&loaded.records);
                    out += &format!("  working {} last {:?}\n", fold.working, fold.last);
                    for record in &loaded.records {
                        let text = format!("{record:?}");
                        out += &format!("  · {}\n", text.chars().take(160).collect::<String>());
                    }
                }
                Err(error) => {
                    out += &format!("  (not loadable while held: {error:#}); raw:\n");
                    for line in std::fs::read_to_string(&entry).unwrap_or_default().lines() {
                        out += &format!("  · {}\n", line.chars().take(200).collect::<String>());
                    }
                }
            }
        }
    }
    out += &format!("--- store working index: {:?} ---\n", store(dir).working());
    out += &format!(
        "--- terminal trace ---\n{}\n",
        std::fs::read_to_string(dir.join("trace")).unwrap_or_else(|e| format!("(no trace: {e})"))
    );
    let ps = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,stat=,command="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let ours: Vec<&str> = ps
        .lines()
        .filter(|line| line.contains(&dir.display().to_string()) || line.contains("sleep 300"))
        .collect();
    out += &format!("--- processes ---\n{}\n", ours.join("\n"));
    out
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(walk(&path));
            } else {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// Wait for the quit question, or fail with `explain_beside_a_daemon`.
fn until_asked_beside(pty: &mut Pty, daemon: &Daemon) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !pty.vt.screen().contains(ASKED) {
        if Instant::now() > deadline || pty.try_exited() {
            let explained = explain_beside_a_daemon(daemon, pty);
            panic!(
                "never asked\n--- screen ---\n{}\n{explained}--- bytes ---\n{}",
                pty.vt.screen(),
                pty.written().escape_debug()
            );
        }
        pty.pump(Duration::from_millis(20));
    }
}

/// What a resumed run answers when it takes up the cut-off turn.
fn recovered() -> String {
    serde_json::json!({ "steps": [{ "text": "recovered after restart" }] }).to_string()
}

fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// This test's scratch directory, with nothing left from an earlier run.
fn scratch() -> PathBuf {
    let dir = Session::directory();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn store(dir: &Path) -> bruh_session_store::LocalStore {
    bruh_session_store::LocalStore::new(&dir.join(".bruh")).expect("session store")
}

/// The one journal the run wrote.
fn journal(dir: &Path) -> PathBuf {
    wait_until("a journal", Duration::from_secs(30), || {
        std::fs::read_dir(dir.join(".bruh/sessions")).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        })
    });
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir.join(".bruh/sessions"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found.remove(0)
}

fn fold(dir: &Path, path: &Path) -> Durable {
    Durable::fold(&store(dir).load(path).expect("load").records)
}

fn indexed(dir: &Path) -> Vec<PathBuf> {
    store(dir).working().expect("working index")
}

fn started(dir: &Path) -> bool {
    dir.join("started").exists()
}

fn wait_started(dir: &Path) {
    wait_until("the command started", Duration::from_secs(60), || {
        started(dir)
    });
}

/// Running turn, journal and index all say so.
fn assert_left_running(dir: &Path, path: &Path) {
    let fold = fold(dir, path);
    assert!(fold.working, "the journal does not say the turn is running");
    assert!(fold.last.is_none(), "{:?}", fold.last);
    assert_eq!(indexed(dir).len(), 1, "the working index lost it");
}

fn assert_stopped(dir: &Path, path: &Path) {
    let fold = fold(dir, path);
    assert!(!fold.working, "the turn is still running in the journal");
    assert_eq!(fold.last, Some(Outcome::Stopped));
    assert!(indexed(dir).is_empty(), "{:?}", indexed(dir));
}

fn text_of(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn tui(script: &str) -> Pty {
    Session::new(script).session().start()
}

/// Type the first message and wait until its command is running.
fn go(pty: &mut Pty, dir: &Path) {
    pty.type_text("go");
    pty.send(key::ENTER);
    wait_started(dir);
}

#[test]
fn a_tui_killed_mid_call_continues_the_turn_when_resumed() {
    let dir = scratch();
    let mut pty = tui(&hanging());
    go(&mut pty, &dir);
    pty.kill();
    let path = journal(&dir);
    assert_left_running(&dir, &path);

    // Nobody to adopt it: the next start says so, and does not resume it.
    let mut other = Session::new(&recovered()).session().start();
    other.until_within(Duration::from_secs(30), |vt| {
        vt.diagnostics_badge().is_some()
    });
    other.send(key::CTRL_W);
    other.until_within(Duration::from_secs(30), |vt| {
        vt.screen().contains("was interrupted")
    });
    other.send(key::CTRL_W);
    other.until_within(Duration::from_secs(30), |vt| {
        !vt.screen().contains("was interrupted") && vt.prompt().is_some()
    });
    other.send(key::CTRL_D);
    other.wait_for_exit(Duration::from_secs(30));
    assert_left_running(&dir, &path);

    // Resumed, the turn goes on by itself: no input, a note to the model.
    let mut pty = Session::new(&recovered())
        .session()
        .resume_path(path.clone())
        .start();
    pty.until_within(Duration::from_secs(60), |vt| {
        vt.screen().contains("recovered after restart")
    });
    wait_until("the turn ended", Duration::from_secs(30), || {
        !fold(&dir, &path).working
    });
    let fold = fold(&dir, &path);
    assert_eq!(fold.last, Some(Outcome::Done));
    assert!(indexed(&dir).is_empty());
    let journal = text_of(&path);
    assert!(journal.contains("[bruh restarted]"), "no runtime note");
    assert!(
        journal.contains("interrupted: bruh restarted"),
        "the call was not answered as lost"
    );
    pty.send(key::CTRL_D);
    assert!(pty.wait_for_exit(Duration::from_secs(30)).success());
}

#[test]
fn a_closed_terminal_suspends_the_turn_instead_of_stopping_it() {
    let dir = scratch();
    let mut pty = tui(&hanging());
    go(&mut pty, &dir);
    let status = pty.hang_up();
    assert_eq!(status.code(), Some(128 + libc::SIGHUP), "{status:?}");
    assert_left_running(&dir, &journal(&dir));
}

#[test]
fn sigterm_suspends_the_turn_and_sigint_stops_it() {
    for (signal, left_running) in [(libc::SIGTERM, true), (libc::SIGINT, false)] {
        let dir = scratch();
        let mut pty = tui(&hanging());
        go(&mut pty, &dir);
        assert_eq!(unsafe { libc::kill(pty.pid() as i32, signal) }, 0);
        let status = pty.wait_for_exit(Duration::from_secs(30));
        assert_eq!(status.code(), Some(128 + signal), "{status:?}");
        let path = journal(&dir);
        if left_running {
            assert_left_running(&dir, &path);
        } else {
            assert_stopped(&dir, &path);
        }
    }
}

#[test]
fn quitting_mid_turn_without_a_daemon_stops_it_as_before() {
    let dir = scratch();
    let mut pty = tui(&hanging());
    go(&mut pty, &dir);
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(30));
    assert_stopped(&dir, &journal(&dir));
}

/// An in-process terminal beside a daemon that answers on its socket.
fn beside_a_daemon(daemon: &Daemon) -> Pty {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bruh"));
    cmd.args([
        "--provider",
        "mock/default",
        "--storage",
        "jsonl",
        "--socket",
    ])
    .arg(&daemon.socket)
    .env(bruh_core::mock::SCRIPT_ENV, daemon.dir.join("script.json"))
    .env("HOME", &daemon.dir)
    .env_remove("XDG_RUNTIME_DIR")
    .env("LANG", "C.UTF-8")
    .env("TERM", "xterm-256color")
    .env("BRUH_DIAG_TRACE", daemon.dir.join("trace"))
    .current_dir(&daemon.dir);
    let mut pty = Pty::spawn(cmd, 100, 24).expect("pty");
    pty.until_within(Duration::from_secs(60), |vt| vt.prompt().is_some());
    pty
}

const ASKED: &str = "A turn is still running";

#[test]
fn quitting_mid_turn_beside_a_daemon_asks_and_background_leaves_it_running() {
    let daemon = Daemon::start(&hanging_traced());
    let mut pty = beside_a_daemon(&daemon);
    go(&mut pty, &daemon.dir);
    pty.send(key::CTRL_D);
    until_asked_beside(&mut pty, &daemon);

    // Cancel: the turn keeps running and so does the terminal.
    pty.send(b"c");
    pty.until_volatile(|vt| !vt.screen().contains(ASKED));
    pty.pump_for(Duration::from_millis(300));

    pty.send(key::CTRL_D);
    pty.until_volatile(|vt| vt.screen().contains(ASKED));
    pty.send(b"b");
    let status = pty.wait_for_exit(Duration::from_secs(30));
    assert!(status.success(), "{status:?}");
    let path = journal(&daemon.dir);
    assert_left_running(&daemon.dir, &path);
}

#[test]
fn quitting_mid_turn_beside_a_daemon_can_still_stop_it() {
    let daemon = Daemon::start(&hanging_traced());
    let mut pty = beside_a_daemon(&daemon);
    go(&mut pty, &daemon.dir);
    pty.send(key::CTRL_D);
    until_asked_beside(&mut pty, &daemon);
    pty.send(b"s");
    pty.wait_for_exit(Duration::from_secs(30));
    assert_stopped(&daemon.dir, &journal(&daemon.dir));
}

/// A daemon that is there but slow to answer is still a daemon: quitting
/// asks rather than stopping the turn. The probe used to give up after
/// 500 ms, which a loaded CI runner exceeded, and the terminal quit and
/// stopped the turn as if no daemon ran.
#[test]
fn quitting_mid_turn_beside_a_slow_daemon_still_asks() {
    let daemon = Daemon::start(&hanging());
    let mut pty = beside_a_daemon(&daemon);
    go(&mut pty, &daemon.dir);
    daemon.pause(true);
    pty.send(key::CTRL_D);
    // Longer than the old probe's whole budget, then the daemon answers.
    pty.pump_for(Duration::from_millis(1500));
    daemon.pause(false);
    pty.until_volatile(|vt| vt.screen().contains(ASKED));
    pty.send(b"s");
    pty.wait_for_exit(Duration::from_secs(30));
    assert_stopped(&daemon.dir, &journal(&daemon.dir));
}

/// `bruh --plain` with the model's script, its stdin a pipe held open.
fn plain(dir: &Path, script: &str, extra: &[&str]) -> Child {
    std::fs::write(dir.join("script.json"), script).unwrap();
    harness::tool_mode::pin_standard_tools(dir);
    Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args(["--provider", "mock/default", "--plain"])
        .args([
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
        ])
        .args(extra)
        .env(bruh_core::mock::SCRIPT_ENV, dir.join("script.json"))
        .env("HOME", dir)
        .env_remove("XDG_RUNTIME_DIR")
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn exit_of(child: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "bruh did not exit");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn say(child: &mut Child, line: &str) {
    let stdin = child.stdin.as_mut().unwrap();
    writeln!(stdin, "{line}").unwrap();
    stdin.flush().unwrap();
}

#[test]
fn plain_mode_suspends_on_sigterm_and_continues_when_resumed() {
    let dir = scratch();
    let mut child = plain(&dir, &hanging(), &[]);
    say(&mut child, "go");
    wait_started(&dir);
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(exit_of(&mut child).code(), Some(128 + libc::SIGTERM));
    let path = journal(&dir);
    assert_left_running(&dir, &path);

    let mut child = plain(&dir, &recovered(), &["--resume", path.to_str().unwrap()]);
    wait_until("the turn was continued", Duration::from_secs(60), || {
        let fold = fold(&dir, &path);
        !fold.working && fold.last == Some(Outcome::Done)
    });
    assert!(text_of(&path).contains("[bruh restarted]"));
    drop(child.stdin.take());
    assert!(exit_of(&mut child).success());
}

#[test]
fn plain_mode_stops_on_sigint() {
    let dir = scratch();
    let mut child = plain(&dir, &hanging(), &[]);
    say(&mut child, "go");
    wait_started(&dir);
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    assert_eq!(exit_of(&mut child).code(), Some(128 + libc::SIGINT));
    assert_stopped(&dir, &journal(&dir));
}

/// A tool whose process group outlives its command: the shell dies on the
/// first `SIGTERM`, so the call returns, while a member that ignores it keeps
/// the group alive for a second. A stop must not let the turn take its next
/// step in that window.
fn lingering() -> String {
    let command = "touch started; (trap '' TERM; exec sleep 1) >/dev/null 2>&1 & sleep 300";
    serde_json::json!({ "steps": [
        { "calls": [{ "id": "l1", "name": "bash",
            "args": serde_json::json!({ "command": command }).to_string() }] },
        { "text": "all done" },
    ]})
    .to_string()
}

#[test]
fn plain_mode_stops_on_sigint_before_another_step() {
    let dir = scratch();
    let mut child = plain(&dir, &lingering(), &[]);
    say(&mut child, "go");
    wait_started(&dir);
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    assert_eq!(exit_of(&mut child).code(), Some(128 + libc::SIGINT));
    assert_stopped(&dir, &journal(&dir));
}

#[test]
fn a_one_shot_run_stops_on_sigint_before_another_step() {
    let dir = scratch();
    let mut child = plain(&dir, &lingering(), &["-p", "go"]);
    wait_started(&dir);
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    assert_eq!(exit_of(&mut child).code(), Some(128 + libc::SIGINT));
    assert_stopped(&dir, &journal(&dir));
}

#[test]
fn a_one_shot_run_stops_on_sigterm_and_is_never_indexed() {
    let dir = scratch();
    let mut child = plain(&dir, &hanging(), &["-p", "go"]);
    wait_started(&dir);
    // Running, and still not something a daemon may adopt.
    assert!(indexed(&dir).is_empty());
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(exit_of(&mut child).code(), Some(128 + libc::SIGTERM));
    assert_stopped(&dir, &journal(&dir));
}

#[test]
fn a_one_shot_run_records_its_turn_without_listing_it() {
    let command = "(ls -A .bruh/sessions/.working 2>/dev/null || true) > index.txt; touch checked";
    let script = serde_json::json!({ "steps": [
        { "calls": [{ "id": "c1", "name": "bash",
            "args": serde_json::json!({ "command": command }).to_string() }] },
        { "text": "checked" },
    ]})
    .to_string();

    // The same turn in an interactive-style session is listed while it runs...
    let dir = scratch();
    let mut child = plain(&dir, &script, &[]);
    say(&mut child, "go");
    wait_until("checked", Duration::from_secs(60), || {
        dir.join("checked").exists()
    });
    assert!(
        !std::fs::read_to_string(dir.join("index.txt"))
            .unwrap()
            .trim()
            .is_empty(),
        "a plain session's running turn is not in the working index"
    );
    drop(child.stdin.take());
    exit_of(&mut child);

    // ...a one-shot run's is not, though its journal has every fact.
    let dir = scratch();
    let mut child = plain(&dir, &script, &["-p", "go"]);
    assert!(exit_of(&mut child).success());
    assert_eq!(
        std::fs::read_to_string(dir.join("index.txt"))
            .unwrap()
            .trim(),
        ""
    );
    let path = journal(&dir);
    let fold = fold(&dir, &path);
    assert!(!fold.working);
    assert_eq!(fold.last, Some(Outcome::Done));
    assert!(indexed(&dir).is_empty());
}
