use super::*;
use std::time::Instant;

fn request(file: &str, args: &[&str]) -> Request {
    Request {
        file: file.into(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: None,
        env: None,
        input: None,
        timeout: None,
        kill_signal: signal("SIGTERM"),
        max_buffer: 1024 * 1024,
    }
}

fn shell(command: &str) -> Request {
    request("/bin/sh", &["-c", command])
}

#[tokio::test]
async fn scratch_environment_is_captured_and_explicit_empty_env_stays_empty() {
    let journal = crate::process::Journal::new(Some(Path::new("/session.jsonl")))
        .with_scratchpad(Some(Path::new("/scratch/owned")));
    journal
        .enter(async {
            let out = run(
                shell("printf '%s|%s' \"$BRUH_SESSION\" \"$BRUH_SCRATCH\""),
                Path::new("/"),
                None,
            )
            .await;
            assert_eq!(out.stdout, b"/session.jsonl|/scratch/owned");
            let mut req =
                shell("printf '%s|%s' \"${BRUH_SESSION-unset}\" \"${BRUH_SCRATCH-unset}\"");
            req.env = Some(Vec::new());
            let out = run(req, Path::new("/"), None).await;
            assert_eq!(out.stdout, b"unset|unset");
        })
        .await;
}

#[tokio::test]
async fn no_scratch_removes_inherited_environment() {
    if !crate::process::with_inherited_session(
        "process_run::tests::no_scratch_removes_inherited_environment",
    ) {
        return;
    }
    let out = run(
        shell("printf '%s|%s' \"${BRUH_SESSION-unset}\" \"${BRUH_SCRATCH-unset}\""),
        Path::new("/"),
        None,
    )
    .await;
    assert_eq!(out.stdout, b"unset|unset");
}

fn signal(name: &str) -> i32 {
    signals()
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, number)| *number)
        .unwrap()
}

/// Gone, or a zombie nobody will run again.
#[cfg(unix)]
fn gone(pid: i32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(") ")
                    .map(|(_, rest)| rest.starts_with('Z'))
            })
            .unwrap_or(false);
        if !alive || zombie {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_command_line_is_what_runs_and_quotes_only_what_needs_it() {
    assert_eq!(
        shell("cargo clippy 2>&1 | tail; echo $?").command_line(),
        "cargo clippy 2>&1 | tail; echo $?"
    );
    assert_eq!(
        request("git", &["log", "--format=%H %s", "it's", ""]).command_line(),
        "git log '--format=%H %s' 'it'\\''s' ''"
    );
    let mut moved = request("ls", &["-la"]);
    moved.cwd = Some("sub dir".into());
    assert_eq!(moved.command_line(), "cd 'sub dir' && ls -la");
    let mut replaced = shell("echo $HOME");
    replaced.env = Some(vec![("HOME".into(), "/tmp/x y".into())]);
    assert_eq!(
        replaced.command_line(),
        "env -i 'HOME=/tmp/x y' /bin/sh -c 'echo $HOME'"
    );
    // Another shell is not /bin/sh: its program and flag are shown.
    assert_eq!(
        request("/bin/bash", &["-c", "echo hi"]).command_line(),
        "/bin/bash -c 'echo hi'"
    );
    assert_eq!(quote("a;b"), "'a;b'");
    assert_eq!(quote("plain-path/x.rs"), "plain-path/x.rs");
}

#[tokio::test]
async fn separate_streams_exit_status_and_pid() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(
        shell("printf out; printf err >&2; exit 3"),
        dir.path(),
        None,
    )
    .await;
    assert_eq!(out.stdout, b"out");
    assert_eq!(out.stderr, b"err");
    assert_eq!(out.status, Some(3));
    assert_eq!(out.signal, None);
    assert!(out.pid.is_some());
    assert!(!out.success());
    let ok = run(request("echo", &["a b", "c"]), dir.path(), None).await;
    assert_eq!(ok.stdout, b"a b c\n");
    assert!(ok.success());
}

#[tokio::test]
async fn cwd_resolves_against_the_agent_directory_and_env_replaces() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let mut req = shell("pwd; printf '%s|%s' \"$ONLY\" \"$HOME\"");
    req.cwd = Some("sub".into());
    req.env = Some(vec![("ONLY".into(), "1".into())]);
    let out = run(req, dir.path(), None).await;
    let text = String::from_utf8(out.stdout).unwrap();
    let (pwd, vars) = text.split_once('\n').unwrap();
    assert_eq!(
        std::fs::canonicalize(pwd).unwrap(),
        std::fs::canonicalize(dir.path().join("sub")).unwrap()
    );
    assert_eq!(vars, "1|");
}

#[tokio::test]
async fn an_inherited_environment_uses_the_executor_path() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(
        shell("printf %s \"$PATH\""),
        dir.path(),
        Some("/from/executor:/usr/bin:/bin".into()),
    )
    .await;
    assert_eq!(out.stdout, b"/from/executor:/usr/bin:/bin");
}

#[tokio::test]
async fn stdin_receives_input_then_eof() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = request("cat", &[]);
    req.input = Some(b"piped\x00bytes".to_vec());
    let out = run(req, dir.path(), None).await;
    assert_eq!(out.stdout, b"piped\x00bytes");
    // Without input, stdin is at EOF rather than inherited.
    let out = run(request("cat", &[]), dir.path(), None).await;
    assert!(out.success());
    assert!(out.stdout.is_empty());
}

#[tokio::test]
async fn a_missing_program_or_directory_is_a_spawn_error() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(request("bruh-no-such-program", &[]), dir.path(), None).await;
    assert_eq!(out.spawn_error.map(errno_code).as_deref(), Some("ENOENT"));
    assert_eq!(out.pid, None);
    let mut req = shell("true");
    req.cwd = Some("missing".into());
    let out = run(req, dir.path(), None).await;
    assert_eq!(out.spawn_error.map(errno_code).as_deref(), Some("ENOENT"));
}

#[cfg(unix)]
#[tokio::test]
async fn overflow_keeps_exactly_the_limit_and_kills_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = shell("sleep 30 & echo $! > grandchild; yes x");
    req.max_buffer = 1000;
    let started = Instant::now();
    let out = run(req, dir.path(), None).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(out.overflow, Some(Stream::Stdout));
    assert_eq!(out.stdout.len(), 1000);
    assert_eq!(out.signal, Some(signal("SIGTERM")));
    assert!(!out.timed_out);
    let grandchild: i32 = std::fs::read_to_string(dir.path().join("grandchild"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        gone(grandchild),
        "background member survived the overflow kill"
    );
    assert!(gone(-(out.pid.unwrap() as i32)));
}

#[cfg(unix)]
#[tokio::test]
async fn timeout_signals_the_group_with_the_kill_signal() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = shell("sleep 30 & echo $! > grandchild; printf partial; sleep 30");
    req.timeout = Some(Duration::from_millis(200));
    req.kill_signal = signal("SIGINT");
    let started = Instant::now();
    let out = run(req, dir.path(), None).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(out.timed_out);
    assert_eq!(out.stdout, b"partial");
    assert_eq!(out.status, None);
    assert_eq!(out.signal, Some(signal("SIGINT")));
    let grandchild: i32 = std::fs::read_to_string(dir.path().join("grandchild"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(gone(grandchild), "background member survived the timeout");
}

#[cfg(unix)]
#[tokio::test]
async fn a_member_ignoring_the_kill_signal_is_killed_after_the_grace() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = shell("trap '' TERM; sleep 30");
    req.timeout = Some(Duration::from_millis(100));
    let started = Instant::now();
    let out = run(req, dir.path(), None).await;
    assert!(out.timed_out);
    assert!(started.elapsed() < crate::process::GRACE + Duration::from_secs(5));
    assert!(gone(-(out.pid.unwrap() as i32)));
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_the_work_kills_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("grandchild");
    let work = tokio::spawn({
        let cwd = dir.path().to_path_buf();
        async move {
            run(
                shell(
                    "sleep 30 & echo $! > grandchild.tmp; mv grandchild.tmp grandchild; sleep 30",
                ),
                &cwd,
                None,
            )
            .await
        }
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() {
        assert!(Instant::now() < deadline, "child never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    work.abort();
    assert!(work.await.unwrap_err().is_cancelled());
    let grandchild: i32 = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(gone(grandchild), "cancellation orphaned a group member");
}

#[test]
fn signal_and_errno_names_follow_node() {
    assert_eq!(signal_name(signal("SIGTERM")), Some("SIGTERM"));
    assert_eq!(signal_name(signal("SIGABRT")), Some("SIGABRT"));
    let (timeout, overflow) = errno_numbers();
    assert_eq!(errno_code(timeout), "ETIMEDOUT");
    assert_eq!(errno_code(overflow), "ENOBUFS");
    assert_eq!(errno_code(99999), "Unknown system error -99999");
}
