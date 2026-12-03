//! Processes for `Exec` and `Run`. A supervising task owns the child, its
//! process group and the call's [`Active`]; the response stream only receives
//! events. A leader that exits on its own releases its group, so background
//! processes it started keep running. Any other ending (timeout,
//! cancellation, failure, shutdown) kills the group, reaps the leader and
//! drains the group before the call stops counting as active.
use super::{
    error,
    gate::{Active, Gate},
    pty,
};
use crate::process_group::ProcessGroup;
use bruh_sandbox_api::pb::{self, __buffa::oneof::exec_request::Input};
use connectrpc::{ConnectError, InboundStream};
use futures_util::StreamExt;
use std::{
    os::unix::process::ExitStatusExt,
    path::PathBuf,
    process::{ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::mpsc,
    time::Instant,
};

pub(super) type Events = mpsc::Sender<Result<pb::ProcessEvent, ConnectError>>;

const DEFAULT_DIRECTORY: &str = "/workspace";
const DEFAULT_TERM: &str = "xterm-256color";
const CHUNK: usize = 32 * 1024;

pub(super) struct Spec {
    argv: Vec<String>,
    directory: PathBuf,
    environment: Vec<(String, String)>,
    timeout: Option<Duration>,
    terminal: Option<pb::TerminalSize>,
    limit: u64,
}

impl Spec {
    pub(super) fn parse(spec: pb::ProcessSpec, allow_terminal: bool) -> Result<Self, ConnectError> {
        let argv = match (spec.argv.is_empty(), spec.shell.is_empty()) {
            (false, true) => spec.argv,
            (true, false) => vec!["bash".into(), "-c".into(), spec.shell],
            _ => {
                return Err(ConnectError::invalid_argument(
                    "a process needs exactly one of argv and shell",
                ));
            }
        };
        if argv[0].is_empty() || argv.iter().any(|arg| arg.contains('\0')) {
            return Err(ConnectError::invalid_argument("invalid argv"));
        }
        let directory = if spec.working_directory.is_empty() {
            DEFAULT_DIRECTORY.into()
        } else {
            super::absolute(&spec.working_directory)?
        };
        let mut environment: Vec<_> = spec.environment.into_iter().collect();
        if environment
            .iter()
            .any(|(k, v)| k.is_empty() || k.contains(['=', '\0']) || v.contains('\0'))
        {
            return Err(ConnectError::invalid_argument("invalid environment"));
        }
        environment.sort();
        let terminal = spec.terminal.into_option();
        if terminal.is_some() && !allow_terminal {
            return Err(ConnectError::invalid_argument(
                "a terminal is only available to Exec",
            ));
        }
        Ok(Self {
            argv,
            directory,
            environment,
            timeout: (spec.timeout_ms > 0).then(|| Duration::from_millis(spec.timeout_ms)),
            terminal,
            limit: spec.output_limit_bytes,
        })
    }
}

enum Io {
    Pipes {
        stdin: Option<ChildStdin>,
        stdout: Option<ChildStdout>,
        stderr: Option<ChildStderr>,
    },
    Terminal(Arc<pty::Master>),
}

pub(super) struct Process {
    child: Child,
    group: ProcessGroup,
    io: Io,
    deadline: Option<Instant>,
    limit: u64,
}

impl Process {
    pub(super) fn spawn(spec: Spec) -> Result<Self, ConnectError> {
        let started = Instant::now();
        let mut command = Command::new(&spec.argv[0]);
        command
            .args(&spec.argv[1..])
            .current_dir(&spec.directory)
            .env_remove("BRUH_SANDBOX_TOKEN")
            .env_remove("BRUH_SANDBOX_TOKEN_FILE")
            .env_remove("BRUH_SANDBOX_ACTOR_UID_FILE")
            .envs(spec.environment)
            .kill_on_drop(true);
        let master = match &spec.terminal {
            Some(terminal) => {
                let pty = pty::open(terminal.rows, terminal.columns)
                    .map_err(|e| error(e, "allocate a terminal"))?;
                let term = if terminal.term.is_empty() {
                    DEFAULT_TERM
                } else {
                    &terminal.term
                };
                let slave = |pty: &pty::Pty| {
                    pty.slave
                        .try_clone()
                        .map(Stdio::from)
                        .map_err(|e| error(e, "allocate a terminal"))
                };
                command
                    .env("TERM", term)
                    .stdin(slave(&pty)?)
                    .stdout(slave(&pty)?)
                    .stderr(Stdio::from(pty.slave));
                // SAFETY: setsid and ioctl are async-signal-safe.
                unsafe {
                    command.pre_exec(pty::make_controlling);
                }
                Some(pty.master)
            }
            None => {
                command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .process_group(0);
                None
            }
        };
        let mut child = command.spawn().map_err(|e| {
            error(
                e,
                &format!("start {:?} in {}", spec.argv[0], spec.directory.display()),
            )
        })?;
        // The parent's copies of the slave end with the command.
        drop(command);
        let pid = child
            .id()
            .ok_or_else(|| ConnectError::internal("the process exited before it was observed"))?;
        // A terminal process leads a session; job control may spread it over
        // several process groups, all of which the call owns.
        let group = if master.is_some() {
            ProcessGroup::session(pid)
        } else {
            ProcessGroup::new(pid)
        };
        let io = match master {
            Some(master) => Io::Terminal(Arc::new(
                pty::Master::new(master).map_err(|e| error(e, "register the terminal"))?,
            )),
            None => Io::Pipes {
                stdin: child.stdin.take(),
                stdout: child.stdout.take(),
                stderr: child.stderr.take(),
            },
        };
        Ok(Self {
            child,
            group,
            io,
            deadline: spec.timeout.map(|timeout| started + timeout),
            limit: spec.limit,
        })
    }

    pub(super) fn pid(&self) -> u32 {
        self.group.id
    }
}

pub(super) enum Inputs {
    Exec(InboundStream<pb::ExecRequest>),
    Run(Vec<u8>),
}

enum End {
    Exited,
    TimedOut,
    Cancelled,
    Failed(ConnectError),
}

fn event(event: pb::__buffa::oneof::process_event::Event) -> pb::ProcessEvent {
    pb::ProcessEvent {
        event: Some(event),
        ..Default::default()
    }
}

/// Runs the process to its end and reports it. Owns `active` until cleanup
/// has finished.
pub(super) async fn supervise(
    mut process: Process,
    inputs: Inputs,
    events: Events,
    gate: Arc<Gate>,
    active: Active,
) {
    use pb::__buffa::oneof::process_event::Event;
    let output = Output {
        events: &events,
        remaining: AtomicU64::new(if process.limit == 0 {
            u64::MAX
        } else {
            process.limit
        }),
        truncated: AtomicBool::new(false),
    };
    let started = events
        .send(Ok(event(Event::Started(Box::new(pb::ProcessStarted {
            pid: process.pid(),
            ..Default::default()
        })))))
        .await
        .is_ok();
    let end = if !started {
        End::Cancelled
    } else {
        let (mut stdin, out) = match &mut process.io {
            Io::Pipes {
                stdin,
                stdout,
                stderr,
            } => (
                Stdin::Pipe(stdin.take()),
                Out::Pipes(stdout.take(), stderr.take()),
            ),
            Io::Terminal(master) => (
                Stdin::Terminal(master.clone()),
                Out::Terminal(master.clone()),
            ),
        };
        let group = process.group.id;
        let child = &mut process.child;
        let output = &output;
        let finished = async {
            let (status, ()) = tokio::join!(child.wait(), output.pump(out));
            match status {
                Ok(_) => End::Exited,
                Err(e) => End::Failed(error(e, "wait for the process")),
            }
        };
        let inputs = async {
            match inputs {
                Inputs::Exec(requests) => exec_inputs(requests, stdin, group).await,
                Inputs::Run(bytes) => {
                    stdin.write(&bytes).await;
                    stdin.close().await;
                    std::future::pending().await
                }
            }
        };
        let deadline = process.deadline;
        tokio::select! {
            biased;
            _ = events.closed() => End::Cancelled,
            _ = gate.stopped() => End::Failed(ConnectError::unavailable("the guest is shutting down")),
            error = inputs => End::Failed(error),
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => End::TimedOut,
            end = finished => end,
        }
    };
    // A leader that exited on its own (and whose output reached its end)
    // releases its group: background work it left behind keeps running, as
    // with bruh's local shell. Every other ending kills the group, and SIGKILL
    // delivery alone is not quiescence: reap the leader and wait for every
    // ordinary descendant to stop before the call stops counting.
    let Process {
        mut child,
        group,
        io,
        ..
    } = process;
    let reaped = if matches!(end, End::Exited) {
        let reaped = child.wait().await;
        group.release();
        reaped
    } else {
        group.kill();
        let reaped = child.wait().await;
        group.drain().await;
        reaped
    };
    drop(io);
    drop(active);
    let report = match end {
        End::Cancelled => return,
        End::Failed(error) => Err(error),
        End::Exited | End::TimedOut => match reaped {
            Ok(status) => Ok(event(Event::Exited(Box::new(exited(
                status,
                matches!(end, End::TimedOut),
                output.truncated.load(Ordering::Relaxed),
            ))))),
            Err(e) => Err(error(e, "wait for the process")),
        },
    };
    let _ = events.send(report).await;
}

fn exited(status: ExitStatus, timed_out: bool, output_truncated: bool) -> pb::ProcessExited {
    let (exit_code, signal) = match (status.code(), status.signal()) {
        (Some(code), _) => (code, 0),
        (None, Some(signal)) => (128 + signal, signal),
        (None, None) => (255, 0),
    };
    pb::ProcessExited {
        exit_code,
        signal,
        timed_out,
        output_truncated,
        ..Default::default()
    }
}

/// Forwards requests after `start`. Returns only when the call must end with
/// an error; a half-closed stream closes stdin and then waits forever.
async fn exec_inputs(
    mut requests: InboundStream<pb::ExecRequest>,
    stdin: Stdin,
    group: u32,
) -> ConnectError {
    let (data, mut queued) = mpsc::channel::<Vec<u8>>(8);
    let master = match &stdin {
        Stdin::Terminal(master) => Some(master.clone()),
        Stdin::Pipe(_) => None,
    };
    // A process that does not read its stdin must not stop resizes and
    // signals behind it for longer than the queue allows.
    let mut stdin = stdin;
    let writer = async move {
        while let Some(bytes) = queued.recv().await {
            stdin.write(&bytes).await;
        }
        stdin.close().await;
        std::future::pending::<ConnectError>().await
    };
    let reader = async move {
        let data = data;
        loop {
            let request = match requests.next().await {
                None => {
                    drop(data);
                    return std::future::pending().await;
                }
                Some(Err(_)) => return ConnectError::canceled("the request stream broke"),
                Some(Ok(request)) => request.to_owned_message(),
            };
            match request.input {
                Some(Input::Stdin(bytes)) => {
                    if !bytes.is_empty() && data.send(bytes).await.is_err() {
                        return ConnectError::internal("stdin writer stopped");
                    }
                }
                Some(Input::Resize(size)) => {
                    if let Some(master) = &master {
                        master.resize(size.rows, size.columns);
                    }
                }
                Some(Input::Signal(signal)) => {
                    if !(1..=64).contains(&signal) {
                        return ConnectError::invalid_argument(format!("invalid signal {signal}"));
                    }
                    // Under a terminal, the foreground job gets it, as from
                    // a keyboard; otherwise the process group.
                    let target = master
                        .as_ref()
                        .and_then(|master| master.foreground())
                        .unwrap_or(group);
                    unsafe {
                        libc::kill(-(target as i32), signal);
                    }
                }
                Some(Input::Start(_)) => {
                    return ConnectError::invalid_argument("start may only be the first request");
                }
                None => {}
            }
        }
    };
    tokio::select! {
        error = reader => error,
        error = writer => error,
    }
}

enum Stdin {
    Pipe(Option<ChildStdin>),
    Terminal(Arc<pty::Master>),
}

impl Stdin {
    /// Writes what the process accepts. A process that closed its stdin
    /// discards later input; that is not an error of the call.
    async fn write(&mut self, bytes: &[u8]) {
        match self {
            Stdin::Pipe(pipe) => {
                if let Some(writer) = pipe
                    && writer.write_all(bytes).await.is_err()
                {
                    *pipe = None;
                }
            }
            Stdin::Terminal(master) => {
                let _ = master.write_all(bytes).await;
            }
        }
    }

    async fn close(self) {
        match self {
            Stdin::Pipe(pipe) => drop(pipe),
            // A terminal has no separate input to close: send its EOF
            // character, as a user typing ^D would.
            Stdin::Terminal(master) => {
                let eof = master.eof_char();
                let _ = master.write_all(&[eof]).await;
            }
        }
    }
}

enum Out {
    Pipes(Option<ChildStdout>, Option<ChildStderr>),
    Terminal(Arc<pty::Master>),
}

struct Output<'a> {
    events: &'a Events,
    remaining: AtomicU64,
    truncated: AtomicBool,
}

impl Output<'_> {
    /// Pumps output to EOF. A closed response stream stops pumping; the
    /// supervisor notices it separately.
    async fn pump(&self, out: Out) {
        match out {
            Out::Pipes(stdout, stderr) => {
                tokio::join!(self.pipe(stdout, false), self.pipe(stderr, true));
            }
            Out::Terminal(master) => {
                let mut buf = vec![0; CHUNK];
                while let Ok(n @ 1..) = master.read(&mut buf).await {
                    if !self.emit(&buf[..n], false).await {
                        break;
                    }
                }
            }
        }
    }

    async fn pipe(&self, reader: Option<impl AsyncRead + Unpin>, stderr: bool) {
        let Some(mut reader) = reader else { return };
        let mut buf = vec![0; CHUNK];
        while let Ok(n @ 1..) = reader.read(&mut buf).await {
            if !self.emit(&buf[..n], stderr).await {
                break;
            }
        }
    }

    /// Sends what the limit allows; false once the response stream is gone.
    async fn emit(&self, data: &[u8], stderr: bool) -> bool {
        use pb::__buffa::oneof::process_event::Event;
        let n = data.len() as u64;
        let available = self
            .remaining
            .update(Ordering::Relaxed, Ordering::Relaxed, |r| {
                r.saturating_sub(n)
            });
        let keep = n.min(available) as usize;
        if (keep as u64) < n {
            self.truncated.store(true, Ordering::Relaxed);
        }
        if keep == 0 {
            return true;
        }
        let data = data[..keep].to_vec();
        let event = event(if stderr {
            Event::Stderr(data)
        } else {
            Event::Stdout(data)
        });
        self.events.send(Ok(event)).await.is_ok()
    }
}
