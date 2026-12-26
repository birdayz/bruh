use super::*;
use std::path::Path;
use std::process::Stdio;
use std::time::Instant;

/// `sh -c script` leading its own group, adopted into `scope`.
fn spawn_in(script: &str, scope: &Scope) -> (tokio::process::Child, Group) {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    isolate(&mut cmd);
    let child = cmd.spawn().unwrap();
    let group = Group::adopt_in(child.id(), scope);
    (child, group)
}

/// Orphaned members are reaped by init, not instantly; poll briefly.
async fn gone(pgid: i32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !group_exists(pgid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

async fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn dropping_a_group_kills_the_leader_and_what_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let scope = Scope::new();
    let (mut child, group) = spawn_in(
        &format!("sleep 100 & touch '{}'; wait", ready.display()),
        &scope,
    );
    let pgid = group.pgid().unwrap();
    wait_for(&ready).await;
    assert_eq!(scope.groups(), [pgid]);
    assert!(Scope::root().groups().contains(&pgid));

    drop(group);
    let _ = child.wait().await;
    assert!(gone(pgid).await, "group {pgid} survived its guard");
    assert!(scope.groups().is_empty());
    assert!(!Scope::root().groups().contains(&pgid));
}

#[tokio::test]
async fn terminate_asks_first_and_the_group_can_clean_up() {
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let cleaned = dir.path().join("cleaned");
    let scope = Scope::new();
    let (mut child, _group) = spawn_in(
        &format!(
            "trap 'touch \"{}\"; exit 0' TERM; touch '{}'; while :; do sleep 0.05; done",
            cleaned.display(),
            ready.display()
        ),
        &scope,
    );
    let pgid = scope.groups()[0];
    wait_for(&ready).await;

    let reaped = tokio::spawn(async move { child.wait().await });
    let started = Instant::now();
    scope.terminate(Duration::from_secs(5)).await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "waited out the grace for a group that ended on TERM"
    );
    assert!(cleaned.exists(), "SIGTERM handler never ran");
    let _ = reaped.await;
    assert!(gone(pgid).await);
}

#[tokio::test]
async fn terminate_escalates_to_sigkill_after_the_grace() {
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let scope = Scope::new();
    // TERM is ignored, and ignored dispositions survive exec: `sleep` ignores it too.
    let (mut child, _group) = spawn_in(
        &format!(
            "trap '' TERM; sleep 100 & touch '{}'; wait",
            ready.display()
        ),
        &scope,
    );
    let pgid = scope.groups()[0];
    wait_for(&ready).await;
    let reaped = tokio::spawn(async move { child.wait().await });

    let started = Instant::now();
    scope.terminate(Duration::from_millis(300)).await;
    assert!(started.elapsed() >= Duration::from_millis(300));
    let _ = reaped.await;
    assert!(gone(pgid).await, "SIGKILL never came");
}

#[tokio::test]
async fn a_closed_scope_admits_no_new_process() {
    let scope = Scope::new();
    scope.close();
    let (mut child, group) = spawn_in("sleep 100", &scope);
    let pgid = group.pgid().unwrap();
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("adopted into a closed scope and still running")
        .unwrap();
    assert!(!status.success());
    drop(group);
    assert!(gone(pgid).await);
}

#[tokio::test]
async fn the_current_scope_is_task_local_and_released_groups_leave_it() {
    let scope = Scope::new();
    let inside = scope
        .clone()
        .enter(async {
            let mut cmd = tokio::process::Command::new("true");
            isolate(&mut cmd);
            let mut child = cmd.spawn().unwrap();
            let group = Group::adopt(child.id());
            let pgid = group.pgid().unwrap();
            let owned = Scope::current().groups();
            child.wait().await.unwrap();
            group.release();
            (pgid, owned)
        })
        .await;
    assert_eq!(inside.1, [inside.0]);
    assert!(scope.groups().is_empty());
    // Outside any scope, work lands in the root.
    assert!(Arc::ptr_eq(&Scope::current().0, &Scope::root().0));
}

/// A command is told the current journal, and without one has the variable
/// removed rather than inheriting whatever bruh was started with.
#[tokio::test]
async fn a_command_is_told_the_current_journal_or_has_the_variable_removed() {
    let told = |journal: Journal| {
        let mut cmd = tokio::process::Command::new("true");
        journal.apply(&mut cmd);
        cmd.as_std()
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(ToOwned::to_owned)))
            .collect::<Vec<_>>()
    };
    let path = Path::new("/sessions/agents/root/worker-1.jsonl");
    let scratch = Path::new("/scratch/worker-1");
    let inside = Journal::new(Some(path))
        .with_scratchpad(Some(scratch))
        .enter(async { told(Journal::current()) })
        .await;
    assert_eq!(
        inside,
        [
            (SCRATCH_ENV.into(), Some(scratch.into())),
            (SESSION_ENV.into(), Some(path.into())),
        ]
    );
    // Outside any agent's work there is none.
    assert_eq!(Journal::current(), Journal::default());
    assert_eq!(
        told(Journal::current()),
        [(SCRATCH_ENV.into(), None), (SESSION_ENV.into(), None),]
    );
}

/// The crash reaper on its own: it acts on end-of-file only, for the groups
/// still listed, and ignores the signals aimed at bruh's group.
#[tokio::test]
async fn the_reaper_terminates_what_is_still_listed_when_its_pipe_closes() {
    use tokio::io::AsyncWriteExt;
    let scope = Scope::new();
    let (mut kept, kept_group) = spawn_in("sleep 100", &scope);
    let (mut doomed, doomed_group) = spawn_in("trap '' TERM; sleep 100 & wait", &scope);
    let kept_pgid = kept_group.pgid().unwrap();
    let doomed_pgid = doomed_group.pgid().unwrap();

    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(reaper::SCRIPT)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    isolate(&mut cmd);
    let mut reaper = cmd.spawn().unwrap();
    let reaper_pid = reaper.id().unwrap() as i32;
    let mut pipe = reaper.stdin.take().unwrap();
    pipe.write_all(format!("+{kept_pgid}\n+{doomed_pgid}\n-{kept_pgid}\n").as_bytes())
        .await
        .unwrap();
    pipe.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    // What a terminal hangup or `kill` of bruh's group would send.
    unsafe {
        libc::kill(reaper_pid, libc::SIGHUP);
        libc::kill(reaper_pid, libc::SIGTERM);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(group_exists(reaper_pid), "the reaper died of a signal");

    drop(pipe);
    let reaped = tokio::spawn(async move { doomed.wait().await });
    assert!(
        tokio::time::timeout(Duration::from_secs(10), reaper.wait())
            .await
            .is_ok()
    );
    let _ = reaped.await;
    assert!(gone(doomed_pgid).await, "the reaper left a listed group");
    assert!(
        group_exists(kept_pgid),
        "the reaper killed a released group"
    );
    drop(kept_group);
    let _ = kept.wait().await;
    doomed_group.release();
}

#[tokio::test]
async fn adoption_reports_to_a_live_reaper() {
    let scope = Scope::new();
    let (mut child, group) = spawn_in("sleep 100", &scope);
    let pid = reaper_pid().expect("no reaper after an adoption") as i32;
    assert!(group_exists(pid));
    drop(group);
    let _ = child.wait().await;
}

/// What a tool's operation does: start a process group in whatever scope it
/// runs in, then hold it across an await.
async fn hold_a_process(
    ready: tokio::sync::oneshot::Sender<i32>,
    then_panic: bool,
) -> crate::tool::Done {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg("sleep 100 & wait").stdin(Stdio::null());
    isolate(&mut cmd);
    let child = cmd.spawn().unwrap();
    let group = Group::adopt(child.id());
    let _ = ready.send(group.pgid().unwrap());
    tokio::time::sleep(Duration::from_millis(100)).await;
    if then_panic {
        panic!("the tool fell over");
    }
    let _ = child.wait_with_output().await;
    group.release();
    crate::tool::Done::ok("finished")
}

#[tokio::test]
async fn a_panicking_operation_still_tears_down_its_processes() {
    let tasks = crate::task::Tasks::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let id = tasks.spawn("bash", "{}", hold_a_process(tx, true));
    let pgid = rx.await.unwrap();
    assert_eq!(tasks.scope().groups(), [pgid]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while tasks.state(id) == Some(crate::task::State::Running) {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(tasks.take(id).unwrap().text.contains("panicked"));
    assert!(gone(pgid).await, "a panic leaked group {pgid}");
}

#[tokio::test]
async fn shutting_a_task_table_down_terminates_its_processes_gracefully() {
    let tasks = crate::task::Tasks::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let id = tasks.spawn("bash", "{}", hold_a_process(tx, false));
    let pgid = rx.await.unwrap();
    let started = Instant::now();
    tasks.shutdown(GRACE).await;
    // `sleep` ends on TERM: no need to wait out the grace.
    assert!(started.elapsed() < GRACE, "{:?}", started.elapsed());
    assert!(gone(pgid).await);
    assert!(tasks.scope().is_closed());
    assert!(matches!(
        tasks.state(id),
        Some(crate::task::State::Cancelled | crate::task::State::Finished)
    ));
}

#[tokio::test]
async fn dropping_the_last_task_handle_kills_its_processes() {
    let tasks = crate::task::Tasks::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tasks.spawn("bash", "{}", hold_a_process(tx, false));
    let pgid = rx.await.unwrap();
    drop(tasks);
    assert!(gone(pgid).await, "dropping the owner leaked group {pgid}");
}

/// Lines in `path`, once it has at least `n` (the TERM handler's log).
async fn lines_at_least(path: &Path, n: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let lines = std::fs::read_to_string(path).map_or(0, |text| text.lines().count());
        if lines >= n {
            return lines;
        }
        assert!(
            Instant::now() < deadline,
            "{} has {lines} lines, wanted {n}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A group that logs every SIGTERM, so each signal it gets can be counted.
/// It keeps running after the first and exits once it has logged a second, so
/// a stop that signals it again ends without waiting for its `SIGKILL`.
/// Returns the log and the file that says the handler is set.
///
/// The group is this test binary alone (`term_counter_child`), not a shell:
/// a shell forks while it waits, and a signal that lands in a child between
/// its fork and its exec runs the shell's trap there too (bash 3.2, macOS's
/// `sh`), which logs one signal twice.
fn counting_terms(
    dir: &Path,
    scope: &Scope,
) -> (
    tokio::process::Child,
    Group,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let log = dir.join("terms");
    let ready = dir.join("ready");
    let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "process::tests::term_counter_child",
        "--test-threads=1",
    ])
    .env(TERM_LOG, &log)
    .env(TERM_READY, &ready)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    isolate(&mut cmd);
    let child = cmd.spawn().unwrap();
    let group = Group::adopt_in(child.id(), scope);
    (child, group, log, ready)
}

const TERM_LOG: &str = "BRUH_TEST_TERM_LOG";
const TERM_READY: &str = "BRUH_TEST_TERM_READY";

#[cfg(unix)]
static TERM_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
#[cfg(unix)]
static TERMS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Only async-signal-safe calls: one line per signal, and out on the second.
#[cfg(unix)]
extern "C" fn count_term(_: libc::c_int) {
    use std::sync::atomic::Ordering;
    let fd = TERM_FD.load(Ordering::SeqCst);
    // SAFETY: write(2) and _exit(2) are async-signal-safe.
    unsafe { libc::write(fd, b"T\n".as_ptr().cast(), 2) };
    if TERMS.fetch_add(1, Ordering::SeqCst) + 1 >= 2 {
        unsafe { libc::_exit(0) };
    }
}

/// The body of `counting_terms`, run in a copy of this binary it starts.
#[cfg(unix)]
#[test]
fn term_counter_child() {
    use std::os::fd::IntoRawFd;
    let (Some(log), Some(ready)) = (std::env::var_os(TERM_LOG), std::env::var_os(TERM_READY))
    else {
        return;
    };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    TERM_FD.store(file.into_raw_fd(), std::sync::atomic::Ordering::SeqCst);
    // SAFETY: installs a handler that only makes async-signal-safe calls.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = count_term as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut action.sa_mask);
        assert_eq!(
            libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()),
            0
        );
    }
    let ready = std::path::PathBuf::from(ready);
    let partial = ready.with_extension("partial");
    std::fs::write(&partial, "").unwrap();
    std::fs::rename(&partial, &ready).unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// bruh may itself be started with signals ignored (a shell's background job
/// ignores SIGINT); its children must not inherit that, or stopping them by
/// signal only works through the SIGKILL after the grace.
#[cfg(unix)]
#[tokio::test]
async fn an_isolated_child_does_not_inherit_ignored_signals() {
    use std::os::unix::process::ExitStatusExt;
    let mut cmd = tokio::process::Command::new("sh");
    cmd.args(["-c", "kill -INT $$; sleep 5"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // As if inherited: registered before isolate()'s reset, so it runs first.
    // SAFETY: only calls the async-signal-safe `signal`.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            Ok(())
        });
    }
    isolate(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let _group = Group::adopt_in(child.id(), &Scope::new());
    let status = tokio::time::timeout(Duration::from_secs(4), child.wait())
        .await
        .expect("SIGINT stayed ignored in the child")
        .unwrap();
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
}

/// Two stops of one group overlap (at exit the root, the tasks and the agents
/// are stopped at once): the group gets one SIGTERM, not one per stop. A
/// second one would land in the handler the first started.
#[tokio::test]
async fn overlapping_stops_signal_a_group_once() {
    let dir = tempfile::tempdir().unwrap();
    let scope = Scope::new();
    let (mut child, _group, log, ready) = counting_terms(dir.path(), &scope);
    let pgid = scope.groups()[0];
    wait_for(&ready).await;
    let reaped = tokio::spawn(async move { child.wait().await });

    let first = tokio::spawn({
        let scope = scope.clone();
        async move { scope.terminate(Duration::from_secs(30)).await }
    });
    assert_eq!(lines_at_least(&log, 1).await, 1);
    // The second stop only waits, then kills after its own grace: long enough
    // that a second SIGTERM, if one were sent, is logged (and ends the group)
    // before the SIGKILL could hide it.
    let (_kill, kill_now) = tokio::sync::watch::channel(false);
    terminate_scopes_observed(
        std::slice::from_ref(&scope),
        Duration::from_secs(1),
        kill_now,
        |_, _| {},
    )
    .await;
    assert!(
        gone(pgid).await,
        "the second stop did not kill after its grace"
    );
    first.await.unwrap();
    let _ = reaped.await;
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().lines().count(),
        1,
        "signalled again by the overlapping stop"
    );
}

/// A stop that is dropped mid-grace lets go of its groups: a later stop
/// signals them again rather than waiting on a stop that no longer runs.
#[tokio::test]
async fn a_dropped_stop_leaves_its_group_to_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let scope = Scope::new();
    let (mut child, _group, log, ready) = counting_terms(dir.path(), &scope);
    let pgid = scope.groups()[0];
    wait_for(&ready).await;
    let reaped = tokio::spawn(async move { child.wait().await });

    let first = tokio::spawn({
        let scope = scope.clone();
        async move { scope.terminate(Duration::from_secs(30)).await }
    });
    assert_eq!(lines_at_least(&log, 1).await, 1);
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    // A grace far longer than the handler needs: the group exits on its
    // second TERM, so this returns as soon as the handler has run, loaded
    // machine or not.
    let started = Instant::now();
    scope.terminate(Duration::from_secs(10)).await;
    assert!(
        started.elapsed() < Duration::from_secs(9),
        "the group never got a second TERM"
    );
    assert_eq!(
        lines_at_least(&log, 2).await,
        2,
        "the later stop never signalled"
    );
    assert!(gone(pgid).await);
    let _ = reaped.await;
}
