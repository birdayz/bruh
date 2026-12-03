//! The PID1 process is deliberately synchronous and separate from the daemon.
//! Only this process uses waitpid(-1): a daemon command's wait belongs to the
//! daemon until it becomes an orphan and is adopted by init.
use crate::docker;
use anyhow::{Context, Result, bail};
use std::{
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
    path::PathBuf,
    process::{Child, Command, ExitStatus},
    time::{Duration, Instant},
};

const GRACE: Duration = Duration::from_secs(5);
const SIGNALS: [i32; 5] = [
    libc::SIGCHLD,
    libc::SIGTERM,
    libc::SIGINT,
    libc::SIGHUP,
    libc::SIGQUIT,
];

/// `init [--docker] [--docker-storage BYTES] [--vsock PORT | GUEST_SOCKET]`,
/// after `--ready-fd N`.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Options {
    pub(super) listen: Listen,
    pub(super) docker: Option<docker::Options>,
}

/// Where `serve` listens: the guest socket, or a vsock port in a microVM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Listen {
    Socket(PathBuf),
    Vsock(u32),
}

impl Listen {
    /// `serve`'s arguments for it.
    pub(super) fn args(&self) -> Vec<std::ffi::OsString> {
        match self {
            Self::Socket(path) => vec![path.into()],
            Self::Vsock(port) => vec!["--vsock".into(), port.to_string().into()],
        }
    }
}

impl Options {
    pub(super) fn parse(args: impl IntoIterator<Item = String>) -> Result<Self> {
        let mut docker = None;
        let mut storage = None;
        let mut listen = None;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--vsock" if listen.is_some() => bail!("init takes one socket or port"),
                "--vsock" => {
                    let port = args.next().context("--vsock needs a port")?;
                    let port = port
                        .parse()
                        .with_context(|| format!("invalid --vsock port {port:?}"))?;
                    listen = Some(Listen::Vsock(port));
                }
                "--docker" => docker = Some(docker::Options::default()),
                "--docker-storage" => {
                    let bytes = args.next().context("--docker-storage needs a byte count")?;
                    let bytes: u64 = bytes
                        .parse()
                        .ok()
                        .filter(|bytes| *bytes > 0)
                        .with_context(|| format!("invalid --docker-storage {bytes:?}"))?;
                    storage = Some(bytes);
                }
                flag if flag.starts_with("--") => bail!("unknown init option {flag}"),
                _ if listen.is_some() => bail!("init takes one socket or port"),
                _ => listen = Some(Listen::Socket(PathBuf::from(arg))),
            }
        }
        match (&mut docker, storage) {
            (Some(docker), storage) => docker.storage_bytes = storage,
            (None, Some(_)) => bail!("--docker-storage needs --docker"),
            (None, None) => {}
        }
        Ok(Self {
            listen: listen.unwrap_or_else(|| Listen::Socket(bruh_sandbox_api::GUEST_SOCKET.into())),
            docker,
        })
    }
}

/// How long the engine may take to answer `/_ping`.
const ENGINE_START: Duration = Duration::from_secs(60);

pub(super) fn run(options: Options, ready: Option<OwnedFd>) -> Result<ExitStatus> {
    if std::process::id() != 1 {
        bail!("bruh-sandbox-guestd init must run as PID 1");
    }
    let root = unsafe { libc::geteuid() } == 0;
    let engine = options.docker.as_ref().map(docker::prepare).transpose()?;
    let mut command = Command::new(std::env::current_exe().context("locate sandbox daemon")?);
    command.arg("serve");
    if let Some(ready) = &ready {
        let fd = ready.as_raw_fd();
        command.arg(crate::ready::FLAG).arg(fd.to_string());
        unsafe {
            command.pre_exec(move || crate::ready::inherit_in_child(fd));
        }
    }
    command.args(options.listen.args());
    // The workload environment is init's, plus the engine's address.
    if engine.is_some() {
        command
            .env("DOCKER_HOST", docker::HOST)
            .env("TESTCONTAINERS_HOST_OVERRIDE", "127.0.0.1");
    }
    // Workloads always run as UID 1000, whatever the image's USER says; with
    // an engine, in its socket's group.
    if root {
        let groups: Vec<libc::gid_t> = engine.iter().map(|engine| engine.group).collect();
        unsafe {
            command.pre_exec(move || docker::drop_privileges(&groups));
        }
    }
    // `serve` alone signals readiness, and starts only once the engine
    // answers; init drops its copy once serve exists, so the host sees EOF if
    // either dies first.
    let engine = engine.map(|engine| (engine.command, PathBuf::from(docker::SOCKET)));
    supervise(command, ready, engine).map(|result| result.status)
}

struct Signals {
    previous: libc::sigset_t,
    actions: Vec<(i32, libc::sigaction)>,
}
extern "C" fn received(_signal: i32) {}
impl Signals {
    fn block() -> Result<(Self, libc::sigset_t)> {
        // No runtime or background child reaper is started in init.
        let mut set = unsafe { std::mem::zeroed() };
        let mut previous = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut set);
            for signal in SIGNALS {
                libc::sigaddset(&mut set, signal);
            }
        }
        let error = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut previous) };
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error).into());
        }
        let mut signals = Self {
            previous,
            actions: Vec::with_capacity(SIGNALS.len()),
        };
        // Namespace PID1 ignores default-action termination signals. Establish
        // real dispositions even though sigtimedwait consumes blocked signals.
        for signal in SIGNALS {
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            let mut old = unsafe { std::mem::zeroed() };
            action.sa_sigaction = received as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            unsafe {
                libc::sigemptyset(&mut action.sa_mask);
            }
            if unsafe { libc::sigaction(signal, &action, &mut old) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            signals.actions.push((signal, old));
        }
        Ok((signals, set))
    }
}
impl Drop for Signals {
    fn drop(&mut self) {
        unsafe {
            for (signal, action) in &self.actions {
                libc::sigaction(*signal, action, std::ptr::null_mut());
            }
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.previous, std::ptr::null_mut());
        }
    }
}

struct Daemon {
    child: Child,
    reaped: bool,
}
impl Drop for Daemon {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
#[derive(Debug)]
struct Outcome {
    status: ExitStatus,
    #[cfg(test)]
    orphans: usize,
}

/// Reaps every exited child without blocking: `(pid, status)` pairs.
fn reap() -> Result<Vec<(i32, ExitStatus)>> {
    let mut reaped = Vec::new();
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid > 0 {
            reaped.push((pid, ExitStatus::from_raw(status)));
        } else if pid == 0 {
            return Ok(reaped);
        } else {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if error.raw_os_error() != Some(libc::ECHILD) {
                return Err(error.into());
            }
            return Ok(reaped);
        }
    }
}

/// Waits up to `timeout` for a blocked signal.
fn next_signal(set: &libc::sigset_t, timeout: Duration) -> Result<Option<i32>> {
    let timeout = libc::timespec {
        // `as _`: musl deprecates naming `time_t`, whose width it changed.
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as libc::c_long,
    };
    let signal = unsafe { libc::sigtimedwait(set, std::ptr::null_mut(), &timeout) };
    if signal < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EAGAIN)
            || error.kind() == std::io::ErrorKind::Interrupted
        {
            return Ok(None);
        }
        return Err(error.into());
    }
    Ok(Some(signal))
}

// Kept private: unit tests can exercise supervision in an isolated subreaper
// subprocess without exposing a non-PID1 init bypass in the installed CLI.
//
// `engine`, when given, is infrastructure: it starts first, `command` only
// once it answers, and either exiting ends both.
fn supervise(
    mut command: Command,
    ready: Option<OwnedFd>,
    engine: Option<(Command, PathBuf)>,
) -> Result<Outcome> {
    let (signals, set) = Signals::block()?;
    let previous = signals.previous;
    let restore = move || {
        // exec must not inherit init's blocked termination signals.
        if unsafe { libc::sigprocmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    };
    #[cfg(test)]
    let mut orphans = 0;
    let (engine, engine_socket) = match engine {
        Some((command, socket)) => (Some(command), Some(socket)),
        None => (None, None),
    };
    let mut engine = match engine {
        Some(mut engine) => {
            unsafe {
                engine.pre_exec(restore);
            }
            Some(Daemon {
                child: engine.spawn().context("start dockerd")?,
                reaped: false,
            })
        }
        None => None,
    };
    if let Some(engine) = &mut engine {
        let pid = engine.child.id() as i32;
        let deadline = Instant::now() + ENGINE_START;
        loop {
            for (reaped, status) in reap()? {
                if reaped == pid {
                    engine.reaped = true;
                    bail!("dockerd exited while starting: {status}");
                }
                #[cfg(test)]
                {
                    orphans += 1;
                }
            }
            if engine_socket.as_deref().is_some_and(docker::answers) {
                break;
            }
            if Instant::now() >= deadline {
                bail!("the Docker engine did not answer within {ENGINE_START:?}");
            }
            if let Some(signal) = next_signal(&set, Duration::from_millis(100))?
                && signal != libc::SIGCHLD
            {
                bail!("signal {signal} while starting the Docker engine");
            }
        }
    }
    unsafe {
        command.pre_exec(restore);
    }
    let mut daemon = Daemon {
        child: command.spawn().context("start sandbox daemon")?,
        reaped: false,
    };
    drop(ready);
    let pid = daemon.child.id() as i32;
    let engine_pid = engine.as_ref().map(|engine| engine.child.id() as i32);
    let mut status = None;
    let mut engine_failure = None;
    // Set once shutdown started: by a signal, or by one child ending.
    let mut deadline: Option<Instant> = None;
    let mut killed = false;
    loop {
        for (reaped, exit) in reap()? {
            if reaped == pid {
                daemon.reaped = true;
                status = Some(exit);
            } else if Some(reaped) == engine_pid {
                if let Some(engine) = &mut engine {
                    engine.reaped = true;
                }
                if deadline.is_none() {
                    eprintln!("bruh-sandbox-guestd init: dockerd exited: {exit}");
                    // An engine that stops on its own fails the sandbox.
                    engine_failure = Some(if exit.success() {
                        ExitStatus::from_raw(1 << 8)
                    } else {
                        exit
                    });
                }
            } else {
                #[cfg(test)]
                {
                    orphans += 1;
                }
            }
        }
        let mut alive = Vec::with_capacity(2);
        if !daemon.reaped {
            alive.push(pid);
        }
        if let (Some(engine), Some(engine_pid)) = (&engine, engine_pid)
            && !engine.reaped
        {
            alive.push(engine_pid);
        }
        if alive.is_empty() {
            return Ok(Outcome {
                status: engine_failure.or(status).expect("the daemon was reaped"),
                #[cfg(test)]
                orphans,
            });
        }
        if deadline.is_none() && (status.is_some() || engine_failure.is_some()) {
            for pid in &alive {
                unsafe {
                    libc::kill(*pid, libc::SIGTERM);
                }
            }
            deadline = Some(Instant::now() + GRACE);
        }
        if !killed && deadline.is_some_and(|at| Instant::now() >= at) {
            for pid in &alive {
                unsafe {
                    libc::kill(*pid, libc::SIGKILL);
                }
            }
            killed = true;
        }
        // Polling also covers coalesced SIGCHLD and avoids doing work in a
        // signal handler. The wait is bounded so shutdown escalation is timely.
        if let Some(signal) = next_signal(&set, Duration::from_millis(50))?
            && signal != libc::SIGCHLD
        {
            for pid in &alive {
                unsafe {
                    libc::kill(*pid, signal);
                }
            }
            if deadline.is_none() {
                deadline = Some(Instant::now() + GRACE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options_parse_docker_flags_and_the_socket() {
        let parse = |args: &[&str]| Options::parse(strings(args));
        assert_eq!(
            parse(&[]).unwrap(),
            Options {
                listen: Listen::Socket(bruh_sandbox_api::GUEST_SOCKET.into()),
                docker: None
            }
        );
        assert_eq!(
            parse(&["--vsock", "1024", "--docker"]).unwrap(),
            Options {
                listen: Listen::Vsock(1024),
                docker: Some(docker::Options::default())
            }
        );
        assert_eq!(
            parse(&["--docker", "--docker-storage", "1073741824", "/s"]).unwrap(),
            Options {
                listen: Listen::Socket("/s".into()),
                docker: Some(docker::Options {
                    storage_bytes: Some(1 << 30)
                })
            }
        );
        assert_eq!(
            parse(&["/s", "--docker"]).unwrap().docker,
            Some(docker::Options::default())
        );
        for bad in [
            &["--docker-storage", "5"][..],
            &["--docker", "--docker-storage"],
            &["--docker", "--docker-storage", "0"],
            &["--docker", "--docker-storage", "x"],
            &["--dockr"],
            &["/a", "/b"],
            &["/a", "--vsock", "1024"],
            &["--vsock", "x"],
            &["--vsock"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    fn helper(name: &str, dir: &std::path::Path) -> ExitStatus {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("BRUH_SANDBOX_GUESTD_TEST_INIT", dir)
            .status()
            .unwrap()
    }

    /// Serves `/_ping` on `socket` from a thread, once it should.
    fn fake_engine_socket(socket: PathBuf, after: Duration) {
        std::thread::spawn(move || {
            std::thread::sleep(after);
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            for stream in listener.incoming() {
                use std::io::{Read, Write};
                let mut stream = stream.unwrap();
                let mut request = [0; 256];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nOK");
            }
        });
    }

    #[test]
    fn engine_starts_first_and_either_child_ending_stops_both() {
        let dir = tempfile::tempdir().unwrap();
        assert!(helper("init::tests::engine_helper", dir.path()).success());
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        // The daemon started only after the engine answered.
        assert_eq!(read("answered-before-daemon").trim(), "yes");
        // Daemon exit 3 stopped the engine; init reports the daemon's status.
        assert_eq!(read("daemon-exit").trim(), "3");
        assert_eq!(read("engine-term").trim(), "stopped");
        // An engine that exits on its own fails init and stops the daemon.
        assert_eq!(read("engine-died").trim(), "failed");
        assert_eq!(read("daemon-term").trim(), "stopped");
        assert_eq!(
            read("startup"),
            "dockerd exited while starting: exit status: 1"
        );
    }

    #[test]
    fn engine_helper() {
        let Some(dir) = std::env::var_os("BRUH_SANDBOX_GUESTD_TEST_INIT") else {
            return;
        };
        let dir = PathBuf::from(dir);
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        let sh = |script: &str| {
            let mut command = Command::new("sh");
            command.env("DIR", &dir).args(["-c", script]);
            command
        };
        let socket = dir.join("engine.sock");
        fake_engine_socket(socket.clone(), Duration::from_millis(300));
        let daemon = sh(
            r#"test -S "$DIR/engine.sock" && echo yes > "$DIR/answered-before-daemon"; sleep 0.1; exit 3"#,
        );
        let engine = sh(
            r#"trap 'echo stopped > "$DIR/engine-term"; exit 0' TERM; while :; do sleep 0.01; done"#,
        );
        let outcome = supervise(daemon, None, Some((engine, socket.clone()))).unwrap();
        std::fs::write(
            dir.join("daemon-exit"),
            outcome.status.code().unwrap().to_string(),
        )
        .unwrap();

        let daemon = sh(
            r#"trap 'echo stopped > "$DIR/daemon-term"; exit 0' TERM; while :; do sleep 0.01; done"#,
        );
        let engine = sh("sleep 0.3; exit 0");
        let outcome = supervise(daemon, None, Some((engine, socket))).unwrap();
        std::fs::write(
            dir.join("engine-died"),
            if outcome.status.success() {
                "ok"
            } else {
                "failed"
            },
        )
        .unwrap();

        let error = supervise(
            sh("true"),
            None,
            Some((sh("exit 1"), dir.join("never.sock"))),
        )
        .unwrap_err();
        std::fs::write(dir.join("startup"), error.to_string()).unwrap();
    }

    #[test]
    fn non_pid1_is_rejected() {
        assert!(
            run(Options::parse([]).unwrap(), None)
                .unwrap_err()
                .to_string()
                .contains("PID 1")
        );
    }

    #[test]
    fn supervisor_forwards_reaps_orphans_and_leaves_daemon_owned_waits_alone() {
        let dir = tempfile::tempdir().unwrap();
        assert!(helper("init::tests::supervisor_helper", dir.path()).success());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("term"))
                .unwrap()
                .trim(),
            "forwarded"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("wait"))
                .unwrap()
                .trim(),
            "23"
        );
    }

    #[test]
    fn supervisor_helper() {
        let Some(dir) = std::env::var_os("BRUH_SANDBOX_GUESTD_TEST_INIT") else {
            return;
        };
        let dir = PathBuf::from(dir);
        // This subprocess alone adopts descendants; no root or PID namespace.
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        let ready = dir.join("wait");
        let sender = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !ready.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(100));
            // Target the supervising test thread: the Rust harness has other
            // unblocked threads, unlike the real single-threaded PID1 process.
            unsafe {
                libc::syscall(libc::SYS_tgkill, std::process::id(), tid, libc::SIGTERM);
            }
        });
        let mut command = Command::new("sh");
        command.env("DIR", &dir).args([
            "-c",
            r#"
            trap 'echo forwarded > "$DIR/term"; exit 0' TERM
            sh -c 'sleep 0.03 </dev/null >/dev/null 2>&1 & echo $! > "$DIR/orphan"'
            sh -c 'exit 23' & owned=$!
            # The orphan belongs to init now: it is gone once init reaped it.
            while kill -0 "$(cat "$DIR/orphan")" 2>/dev/null; do sleep 0.01; done
            wait "$owned"; echo $? > "$DIR/wait"
            while :; do sleep 0.01; done
        "#,
        ]);
        let result = supervise(command, None, None).unwrap();
        sender.join().unwrap();
        assert!(result.status.success());
        assert!(result.orphans >= 1, "init did not reap the orphan");
        let orphan = std::fs::read_to_string(dir.join("orphan")).unwrap();
        assert!(!std::path::Path::new(&format!("/proc/{}", orphan.trim())).exists());
    }
}
