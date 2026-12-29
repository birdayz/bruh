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
    let termed = marker(dir, "termed");
    background_script_trapping(dir, &format!("touch \"{}\"; exit 143", termed.display()))
}

/// `background_script` whose TERM trap runs `trap`.
fn background_script_trapping(dir: &Path, trap: &str) -> String {
    let pgid = marker(dir, "pgid");
    let command = format!(
        "trap '{trap}' TERM; sleep 300 & echo $$ > \"{p}.tmp\"; mv \"{p}.tmp\" \"{p}\"; wait",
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
    let script = background_script(dir.path());
    start_with(dir, &script)
}

/// `start` with the model's `script`, in `dir`.
fn start_with(dir: tempfile::TempDir, script: &str) -> Run {
    let script_path = dir.path().join("script.json");
    std::fs::write(&script_path, script).unwrap();
    harness::tool_mode::pin_standard_tools(dir.path());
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

/// A terminal that closes hangs up its session leader and its foreground
/// process group, and bruh is both: one hangup can arrive as two `SIGHUP`s.
/// The second is not a human asking twice, so the teardown the first started
/// still gives the background command its grace.
#[test]
fn a_repeated_hangup_does_not_cut_the_teardown_short() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = dir.path().join("script.json");
    let pgid = marker(dir.path(), "pgid");
    let termed = marker(dir.path(), "termed");
    // Slow to clean up, so the second hangup lands while it does.
    let command = format!(
        "trap 'sleep 1; touch \"{}\"; exit 143' TERM; sleep 300 & echo $$ > \"{p}.tmp\"; mv \"{p}.tmp\" \"{p}\"; wait",
        termed.display(),
        p = pgid.display(),
    );
    let script = serde_json::json!({ "steps": [
        { "calls": [{ "id": "b1", "name": "bash",
            "args": serde_json::json!({ "command": command, "background": true }).to_string() }] },
        { "text": "started" },
    ]});
    std::fs::write(&script_path, script.to_string()).unwrap();
    harness::tool_mode::pin_standard_tools(dir.path());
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
    let mut run = Run {
        pgid: read_pgid(dir.path()),
        child,
        dir,
    };
    run.signal(libc::SIGHUP);
    std::thread::sleep(Duration::from_millis(300));
    run.signal(libc::SIGHUP);
    let status = run.exit();
    assert_eq!(status.code(), Some(128 + libc::SIGHUP), "{status:?}");
    assert!(
        !group_exists(run.pgid),
        "the background command outlived bruh"
    );
    assert!(
        run.termed(),
        "the second hangup killed it without its grace"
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

/// A one-shot run doesn't wait on a detached launch, and its teardown (and
/// reaper) leave the separate process group alone.
#[test]
fn a_detached_script_launch_outlives_the_one_shot_run() {
    let dir = tempfile::tempdir().unwrap();
    let source = r#"
        const receipt = await bash('trap -p DEBUG EXIT > traps; echo $$ > pgid.tmp; mv pgid.tmp pgid; exec sleep 40', {detach: true});
        if (!Number.isInteger(receipt.pgid)) throw new Error('expected a process group');
        await write('receipt', String(receipt.pgid));
    "#;
    let script = serde_json::json!({"steps": [
        {"calls": [{"id": "b1", "name": "script", "args": serde_json::json!({"source": source}).to_string()}]},
        {"text": "started"},
    ]});
    let mut run = start_one_shot(dir, script, false);
    let status = run.exit();
    assert!(status.success(), "{status:?}");
    assert_eq!(
        std::fs::read_to_string(marker(run.dir.path(), "receipt")).unwrap(),
        run.pgid.to_string()
    );
    assert_eq!(
        unsafe { libc::getsid(run.pgid) },
        run.pgid,
        "not in its own session"
    );
    assert!(group_exists(run.pgid), "detached launch ended with bruh");
    let traps = std::fs::read_to_string(marker(run.dir.path(), "traps")).unwrap();
    assert!(!traps.contains("__bruh_pipes"), "{traps}");
}

/// Set `tools.one_shot.background_wait_secs` in `home`'s config.
fn background_wait(home: &Path, secs: u64) {
    let path = home.join(".bruh/config.yaml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!("tools:\n  one_shot:\n    background_wait_secs: {secs}\n"),
    )
    .unwrap();
}

fn start_one_shot(dir: tempfile::TempDir, script: serde_json::Value, prompt_stdin: bool) -> Run {
    start_one_shot_with_stderr(dir, script, prompt_stdin, Stdio::null())
}

fn start_one_shot_with_stderr(
    dir: tempfile::TempDir,
    script: serde_json::Value,
    prompt_stdin: bool,
    stderr: Stdio,
) -> Run {
    let script_path = marker(dir.path(), "script.json");
    std::fs::write(&script_path, script.to_string()).unwrap();
    harness::tool_mode::pin_standard_tools(dir.path());
    let prompt = "Start the process and leave it running.";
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
            "-p",
            if prompt_stdin {
                "--prompt-stdin"
            } else {
                prompt
            },
        ])
        .env(bruh_core::mock::SCRIPT_ENV, &script_path)
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .stdin(if prompt_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    if prompt_stdin {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(prompt.as_bytes())
            .unwrap();
    }
    let pgid = read_pgid(dir.path());
    Run { child, dir, pgid }
}

fn one_shot_interrupts_background_work(
    trap: &str,
    via_script: bool,
    prompt_stdin: bool,
) -> Duration {
    let dir = tempfile::tempdir().unwrap();
    let release = marker(dir.path(), "release");
    let command = format!(
        "trap '{trap}' INT; trap 'touch termed; exit 143' TERM; \
         echo $$ > pgid.tmp; mv pgid.tmp pgid; for i in {{1..400}}; do sleep 0.1; done"
    );
    let (tool, args) = if via_script {
        let source = format!(
            "return await bash({})",
            serde_json::to_string(&command).unwrap()
        );
        (
            "script",
            serde_json::json!({"source": source, "background": true}),
        )
    } else {
        (
            "bash",
            serde_json::json!({"command": command, "background": true}),
        )
    };
    let script = serde_json::json!({"steps": [
        {"calls": [{"id": "b1", "name": tool, "args": args.to_string()}]},
        {"text": "done", "finish_gate": {"entered": marker(dir.path(), "final"), "release": release}},
    ]});
    background_wait(dir.path(), 0);
    let mut run = start_one_shot(dir, script, prompt_stdin);
    assert!(group_exists(run.pgid));
    let started = Instant::now();
    std::fs::write(release, "").unwrap();
    let status = run.exit();
    assert!(status.success(), "{status:?}");
    let elapsed = started.elapsed();
    wait_until("the process group is gone", Duration::from_secs(3), || {
        !group_exists(run.pgid)
    });
    assert!(
        marker(run.dir.path(), "interrupted").exists(),
        "missing SIGINT"
    );
    assert!(
        !run.termed(),
        "ordinary teardown raced the SIGINT with SIGTERM"
    );
    elapsed
}

#[test]
fn a_one_shot_stops_background_work_on_its_final_answer() {
    for prompt_stdin in [false, true] {
        let elapsed =
            one_shot_interrupts_background_work("touch interrupted; exit 130", false, prompt_stdin);
        assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    }
}

#[test]
fn a_one_shot_does_not_wait_for_a_background_script_to_drop_its_renderer_sender() {
    let elapsed = one_shot_interrupts_background_work("touch interrupted; exit 130", true, false);
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
}

#[test]
fn a_one_shot_escalates_to_sigkill_after_the_interrupt_grace_period() {
    let elapsed = one_shot_interrupts_background_work("touch interrupted", false, false);
    assert!(elapsed >= bruh_core::process::GRACE, "took {elapsed:?}");
    assert!(elapsed < Duration::from_secs(7), "took {elapsed:?}");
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

/// A hangup that arrives after the frontend has already ended is that same
/// closed terminal reported late: the teardown still gives the background
/// command its `SIGTERM` and grace, and bruh exits `128 + SIGHUP`, printing
/// no resume hint, as if the hangup had come first. On macOS the key reader
/// often sees the closed pty before the `SIGHUP` is handled, so the frontend
/// returns first (`closing_the_tuis_terminal_leaves_no_orphan`). Here the
/// frontend ends first by Ctrl-D (the TUI on its embedded host) or end of
/// input (plain mode), which makes the order certain. The in-process TUI
/// ends its background commands before its frontend returns, so a hangup
/// then still finds the frontend running and is handled as the first signal.
#[test]
fn a_hangup_after_the_frontend_ended_is_why_bruh_ended() {
    let scratch = harness::Session::directory();
    std::fs::create_dir_all(&scratch).unwrap();
    for stale in ["pgid", "terming", "hung-up", "termed"] {
        let _ = std::fs::remove_file(scratch.join(stale));
    }
    let script = background_script_trapping(&scratch, &slow_trap(&scratch));
    // Saved, so a resume hint would be printed; on the embedded host, where
    // the frontend returns before the teardown signals the command.
    let mut pty = harness::Session::new(&script).session().start();
    pty.type_text("go");
    pty.send(harness::key::ENTER);
    let pgid = read_pgid(&scratch);
    pty.until(|vt| vt.screen().contains("started"));
    pty.send(harness::key::CTRL_D);
    let terming = marker(&scratch, "terming");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !terming.exists() {
        assert!(
            Instant::now() < deadline,
            "the teardown never signalled the command"
        );
        pty.pump(Duration::from_millis(20));
    }
    assert_eq!(unsafe { libc::kill(pty.pid() as i32, libc::SIGHUP) }, 0);
    std::fs::write(marker(&scratch, "hung-up"), "").unwrap();
    let status = pty.wait_for_exit(Duration::from_secs(30));
    assert_eq!(status.code(), Some(128 + libc::SIGHUP), "{status:?}");
    assert!(
        marker(&scratch, "termed").exists(),
        "the hangup cut the command's grace short"
    );
    assert!(
        !pty.written().contains("--resume"),
        "a resume hint for a terminal that is gone"
    );
    wait_until("the process group is gone", Duration::from_secs(3), || {
        !group_exists(pgid)
    });

    let dir = tempfile::tempdir().unwrap();
    let script = background_script_trapping(dir.path(), &slow_trap(dir.path()));
    let mut run = start_with(dir, &script);
    drop(run.child.stdin.take());
    wait_until(
        "the teardown signalled the command",
        Duration::from_secs(30),
        || marker(run.dir.path(), "terming").exists(),
    );
    run.signal(libc::SIGHUP);
    std::fs::write(marker(run.dir.path(), "hung-up"), "").unwrap();
    let status = run.exit();
    assert_eq!(status.code(), Some(128 + libc::SIGHUP), "{status:?}");
    assert!(run.termed(), "the hangup cut the command's grace short");
}

/// A TERM trap that marks `terming` as it starts, then holds the teardown
/// open until the test has sent its signal (`hung-up`, at most 20 s), then
/// marks `termed`: the signal lands while it runs, by order, not by a timer.
fn slow_trap(dir: &Path) -> String {
    format!(
        "touch \"{}\"; i=0; while [ ! -e \"{}\" ] && [ $i -lt 200 ]; do sleep 0.1; i=$((i+1)); done; touch \"{}\"; exit 143",
        marker(dir, "terming").display(),
        marker(dir, "hung-up").display(),
        marker(dir, "termed").display(),
    )
}

/// The first answer triggers a check-in even though the task cannot yet finish.
/// The task then completes and starts its own, separate completion turn.
#[test]
fn a_one_shot_delivers_a_background_completion_before_it_exits() {
    let dir = tempfile::tempdir().unwrap();
    let command = "echo $$ > pgid.tmp; mv pgid.tmp pgid; while [ ! -e noticed ]; do sleep 0.1; done; echo built";
    let script = serde_json::json!({"steps": [
        {"calls": [{"id": "b1", "name": "bash",
            "args": serde_json::json!({"command": command, "background": true}).to_string()}]},
        {"text": "The build is still running; I'll check it when it finishes."},
        {"calls": [{"id": "n1", "name": "bash",
            "args": serde_json::json!({"command": "touch noticed"}).to_string()}]},
        {"text": "Waiting for the build."},
        {"calls": [{"id": "c1", "name": "bash",
            "args": serde_json::json!({"command": "touch delivered"}).to_string()}]},
        {"text": "built"},
    ]});
    let mut run = start_one_shot(dir, script, false);
    let started = Instant::now();
    let status = run.exit();
    assert!(status.success(), "{status:?}");
    assert!(
        marker(run.dir.path(), "delivered").exists(),
        "the completion notice never reached the model"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );
}

/// The one-shot check-in and idle wait do not disable a tool's deadline.
#[test]
fn a_one_shot_delivers_a_background_timeout_before_it_exits() {
    let dir = tempfile::tempdir().unwrap();
    let command = "echo $$ > pgid.tmp; mv pgid.tmp pgid; sleep 40; touch finished";
    let script = serde_json::json!({"steps": [
        {"calls": [{"id": "b1", "name": "bash",
            "args": serde_json::json!({"command": command, "background": true, "timeout_ms": 2000}).to_string()}]},
        {"text": "started"},
        {"text": "I'll wait for its result."},
        {"calls": [{"id": "c1", "name": "bash",
            "args": serde_json::json!({"command": "touch delivered"}).to_string()}]},
        {"text": "done"},
    ]});
    let mut run = start_one_shot(dir, script, true);
    let status = run.exit();
    assert!(status.success(), "{status:?}");
    assert!(marker(run.dir.path(), "delivered").exists());
    assert!(!marker(run.dir.path(), "finished").exists());
    wait_until("the process group is gone", Duration::from_secs(3), || {
        !group_exists(run.pgid)
    });
}

/// With `tools.one_shot.background_wait_secs` set, the run stops what is left
/// once the limit passes, the ordinary way, `SIGINT` first.
#[test]
fn a_one_shot_stops_background_work_when_its_wait_runs_out() {
    let dir = tempfile::tempdir().unwrap();
    let command = "trap 'touch interrupted; exit 130' INT; \
         echo $$ > pgid.tmp; mv pgid.tmp pgid; for i in {1..400}; do sleep 0.1; done";
    let script = serde_json::json!({"steps": [
        {"calls": [{"id": "b1", "name": "bash",
            "args": serde_json::json!({"command": command, "background": true}).to_string()}]},
        {"text": "started"},
    ]});
    background_wait(dir.path(), 1);
    // Started before bruh: the wait begins only after the model's answer, so
    // this is a lower bound however long startup took.
    let started = Instant::now();
    let mut run = start_one_shot(dir, script, false);
    let status = run.exit();
    assert!(status.success(), "{status:?}");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(1),
        "did not wait: {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(8), "took {elapsed:?}");
    wait_until("the process group is gone", Duration::from_secs(3), || {
        !group_exists(run.pgid)
    });
    assert!(
        marker(run.dir.path(), "interrupted").exists(),
        "missing SIGINT"
    );
}

/// SIGINT and SIGTERM still start graceful teardown during an idle wait.
#[test]
fn signals_end_a_one_shot_waiting_for_background_work() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        signal_during_background_wait(signal);
    }
}

fn signal_during_background_wait(signal: libc::c_int) {
    let dir = tempfile::tempdir().unwrap();
    let command = "trap 'touch interrupted; exit 130' INT; \
         echo $$ > pgid.tmp; mv pgid.tmp pgid; for i in {1..400}; do sleep 0.1; done";
    let script = serde_json::json!({"steps": [
        {"calls": [{"id": "b1", "name": "bash",
            "args": serde_json::json!({"command": command, "background": true}).to_string()}]},
        {"text": "started"},
        {"text": "No further work."},
    ]});
    let stderr_path = marker(dir.path(), "stderr");
    let stderr = std::fs::File::create(&stderr_path).unwrap();
    let mut run = start_one_shot_with_stderr(dir, script, false, stderr.into());
    wait_until("the background wait", Duration::from_secs(10), || {
        std::fs::read_to_string(&stderr_path)
            .is_ok_and(|text| text.contains("waiting for 1 background task"))
    });
    assert!(group_exists(run.pgid), "stopped without waiting");
    let started = Instant::now();
    run.signal(signal);
    let status = run.exit();
    assert_eq!(status.code(), Some(128 + signal), "{status:?}");
    let stderr = std::fs::read_to_string(stderr_path).unwrap();
    let announcement = stderr
        .lines()
        .find(|line| line.contains("waiting for 1 background task"))
        .expect("the background wait was not announced");
    assert!(
        announcement.contains("(up to"),
        "the default one-shot wait must be bounded: {announcement}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "took {:?}",
        started.elapsed()
    );
    wait_until("the process group is gone", Duration::from_secs(3), || {
        !group_exists(run.pgid)
    });
}
