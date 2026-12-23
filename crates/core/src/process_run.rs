//! Structured child processes for coordinators, such as Node's `child_process`
//! in scripts.
//!
//! Ownership is [`crate::process`]'s: the child leads its own process group,
//! which a [`crate::process::Group`] kills when the work is dropped. This module
//! adds what a structured caller needs and the model-facing `bash` tool does not:
//! argv execution, separate stdout/stderr bounded by a caller limit, stdin bytes,
//! environment replacement, and a timeout or overflow that signals the group with
//! a caller-chosen signal before escalating.
//!
//! Admission (catalog, gates, routing) is not decided here; see
//! [`crate::execution`].

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::tool::ToolCtx;

/// One child process, as a structured request rather than shell text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// Program to execute: a path, or a name looked up in PATH (the replacement
    /// environment's PATH when `env` is set).
    pub file: String,
    /// Arguments after argv\[0\].
    pub args: Vec<String>,
    /// Working directory; relative paths resolve against the agent's.
    pub cwd: Option<PathBuf>,
    /// Replaces the whole environment when present. Otherwise the child
    /// inherits bruh's environment with the executor's user PATH and the
    /// agent's [`crate::process::SESSION_ENV`].
    pub env: Option<Vec<(String, String)>>,
    /// Bytes written to stdin before it is closed. Stdin is a pipe that is
    /// closed at once when absent.
    pub input: Option<Vec<u8>>,
    /// Signal the group after this long. `None` waits for the caller's own
    /// deadline (dropping the work kills the group).
    pub timeout: Option<Duration>,
    /// Sent to the group on timeout or overflow; SIGKILL follows after a grace.
    pub kill_signal: i32,
    /// Bytes kept per stream. More output kills the group.
    pub max_buffer: usize,
}

impl Request {
    /// The command a person or a gate reads: what this request actually runs,
    /// as one POSIX shell command line run from the agent's directory.
    ///
    /// `/bin/sh -c <command>` with the inherited environment is the command
    /// itself, verbatim. Everything else is quoted argv, prefixed by the
    /// directory change and environment replacement that apply to it.
    pub fn command_line(&self) -> String {
        let mut line = String::new();
        if let Some(cwd) = &self.cwd {
            line.push_str("cd ");
            line.push_str(&quote(&cwd.to_string_lossy()));
            line.push_str(" && ");
        }
        let shell = self.env.is_none()
            && self.file == "/bin/sh"
            && self.args.len() == 2
            && self.args[0] == "-c";
        if shell {
            line.push_str(&self.args[1]);
            return line;
        }
        if let Some(env) = &self.env {
            line.push_str("env -i ");
            for (key, value) in env {
                line.push_str(&quote(&format!("{key}={value}")));
                line.push(' ');
            }
        }
        let words: Vec<String> = std::iter::once(&self.file)
            .chain(&self.args)
            .map(|word| quote(word))
            .collect();
        line.push_str(&words.join(" "));
        line
    }
}

/// One POSIX shell word. Unquoted when nothing in it is special.
pub fn quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
                )
        });
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// Which stream exceeded its limit first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// What happened, without interpretation. A spawn failure has no streams.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub pid: Option<u32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Exit code when the process exited normally.
    pub status: Option<i32>,
    /// Signal number that terminated the process.
    pub signal: Option<i32>,
    /// OS error number when the process could not be started.
    pub spawn_error: Option<i32>,
    /// The timeout fired and the group was signalled.
    pub timed_out: bool,
    /// A stream exceeded `max_buffer` and the group was signalled.
    pub overflow: Option<Stream>,
}

impl Output {
    /// The process started, exited with status zero and was not cut short.
    pub fn success(&self) -> bool {
        self.spawn_error.is_none()
            && self.status == Some(0)
            && self.signal.is_none()
            && !self.timed_out
            && self.overflow.is_none()
    }
}

/// Structured process execution offered by a shell tool. Admission is the
/// caller's; the executor only decides where and how the child runs.
#[async_trait]
pub trait Runner: Send + Sync {
    /// `Err` means nothing was started. Dropping the future kills the group.
    async fn run_process(&self, request: Request, ctx: &ToolCtx) -> Result<Output, String>;

    /// Start a child with streaming stdio (see [`spawn`]). The outer `Err`
    /// means this executor cannot; the inner one is the spawn's errno.
    async fn spawn_process(
        &self,
        request: Request,
        pipes: Pipes,
        ctx: &ToolCtx,
    ) -> Result<Result<Spawned, i32>, String> {
        let _ = (request, pipes, ctx);
        Err("this executor cannot stream child processes".into())
    }
}

/// Run `request` locally in `cwd`. `path` is the executor's PATH for an
/// inherited environment.
pub async fn run(request: Request, cwd: &Path, path: Option<OsString>) -> Output {
    let mut command = tokio::process::Command::new(&request.file);
    command.args(&request.args).current_dir(match &request.cwd {
        Some(dir) => cwd.join(dir),
        None => cwd.to_path_buf(),
    });
    match &request.env {
        Some(env) => {
            command.env_clear();
            command.envs(env.iter().map(|(key, value)| (key, value)));
        }
        None => {
            if let Some(path) = path {
                command.env("PATH", path);
            }
            crate::process::Journal::current().apply(&mut command);
        }
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::process::isolate(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Output {
                spawn_error: Some(error.raw_os_error().unwrap_or(0)),
                ..Output::default()
            };
        }
    };
    let pid = child.id();
    // No await between spawn and adoption: the group is owned from here on.
    let group = crate::process::Group::adopt(pid);

    let overflow = Arc::new(AtomicU8::new(0));
    let tripped = Arc::new(tokio::sync::Notify::new());
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let input = request.input.clone();
    let limit = request.max_buffer;
    let collect = async {
        let (out, err, ()) = tokio::join!(
            capture(stdout, limit, 1, &overflow, &tripped),
            capture(stderr, limit, 2, &overflow, &tripped),
            feed(stdin, input),
        );
        (out, err, child.wait().await)
    };
    tokio::pin!(collect);
    let trigger = async {
        match request.timeout {
            Some(timeout) => tokio::select! {
                () = tokio::time::sleep(timeout) => true,
                () = tripped.notified() => false,
            },
            None => {
                tripped.notified().await;
                false
            }
        }
    };
    let mut timed_out = false;
    let (stdout, stderr, status) = tokio::select! {
        biased;
        finished = &mut collect => {
            // It exited and closed its streams: nothing of ours is left to kill,
            // and the pid may already belong to something else.
            group.release();
            finished
        }
        timeout = trigger => {
            timed_out = timeout;
            let (finished, ()) = tokio::join!(
                &mut collect,
                group.terminate(request.kill_signal, crate::process::GRACE),
            );
            finished
        }
    };
    let overflow = match overflow.load(Ordering::Acquire) {
        1 => Some(Stream::Stdout),
        2 => Some(Stream::Stderr),
        _ => None,
    };
    let (status, signal) = match status {
        Ok(status) => (status.code(), exit_signal(&status)),
        Err(_) => (None, None),
    };
    Output {
        pid,
        stdout,
        stderr,
        status,
        signal,
        spawn_error: None,
        // An overflow that raced the timer is still the overflow that killed it.
        timed_out: timed_out && overflow.is_none(),
        overflow,
    }
}

/// Which of a streaming child's standard streams are pipes; the others are
/// `/dev/null`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pipes {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

/// What a streaming child does, in order: output chunks as they arrive, then
/// its exit once both output streams have closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit {
        status: Option<i32>,
        signal: Option<i32>,
    },
}

/// A running child, as Node's `spawn` sees it. Dropping it kills the child's
/// process group if it is still running.
pub struct Spawned {
    pub pid: Option<u32>,
    /// Bounded: a reader that falls behind stops the pipes being read, so a
    /// child writing faster than it is consumed blocks, as on a full pipe.
    pub events: tokio::sync::mpsc::Receiver<Event>,
    /// Its stdin pipe, until closed (dropped).
    pub stdin: Option<tokio::process::ChildStdin>,
    group: Arc<std::sync::Mutex<Option<crate::process::Group>>>,
}

impl Spawned {
    /// Send `signal` to the child itself, as `ChildProcess.kill` does. False
    /// once it has exited.
    pub fn kill(&self, signal: i32) -> bool {
        let running = self.group.lock().unwrap().is_some();
        match (running, self.pid.and_then(|pid| i32::try_from(pid).ok())) {
            // SAFETY: signalling our own child, which is still unreaped.
            (true, Some(pid)) => unsafe { libc::kill(pid, signal) == 0 },
            _ => false,
        }
    }

    /// Send `signal` to the child's whole process group, which stays owned
    /// until the child has exited and its output streams have closed. False
    /// after that, or when nothing in the group could be signalled.
    pub fn signal_group(&self, signal: i32) -> bool {
        self.group
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|group| group.signal(signal))
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        // The Group's own drop kills it.
        self.group.lock().unwrap().take();
    }
}

/// Output chunks (of up to 64 KiB) a streaming child's reader may fall behind.
const EVENT_BACKLOG: usize = 8;

/// Start `request` locally in `cwd` with streaming stdio. `input`,
/// `timeout` and `max_buffer` do not apply: the caller writes stdin and
/// decides when to kill. `Err` is the spawn's errno.
pub fn spawn(
    request: &Request,
    pipes: Pipes,
    cwd: &Path,
    path: Option<OsString>,
) -> Result<Spawned, i32> {
    let mut command = tokio::process::Command::new(&request.file);
    command.args(&request.args).current_dir(match &request.cwd {
        Some(dir) => cwd.join(dir),
        None => cwd.to_path_buf(),
    });
    match &request.env {
        Some(env) => {
            command.env_clear();
            command.envs(env.iter().map(|(key, value)| (key, value)));
        }
        None => {
            if let Some(path) = path {
                command.env("PATH", path);
            }
            crate::process::Journal::current().apply(&mut command);
        }
    }
    let stdio = |piped: bool| if piped { Stdio::piped() } else { Stdio::null() };
    command
        .stdin(stdio(pipes.stdin))
        .stdout(stdio(pipes.stdout))
        .stderr(stdio(pipes.stderr));
    crate::process::isolate(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?;
    let pid = child.id();
    // No await between spawn and adoption: the group is owned from here on.
    let group = Arc::new(std::sync::Mutex::new(Some(crate::process::Group::adopt(
        pid,
    ))));
    let (sender, events) = tokio::sync::mpsc::channel(EVENT_BACKLOG);
    let stdin = child.stdin.take();
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let reaper_group = group.clone();
    tokio::spawn(async move {
        let forward = |reader: Option<Box<dyn AsyncRead + Unpin + Send>>, stdout: bool| {
            let sender = sender.clone();
            async move {
                let Some(mut reader) = reader else { return };
                let mut chunk = vec![0; 64 * 1024];
                loop {
                    match reader.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let bytes = chunk[..n].to_vec();
                            let event = if stdout {
                                Event::Stdout(bytes)
                            } else {
                                Event::Stderr(bytes)
                            };
                            // Gone: keep draining until the child is killed.
                            let _ = sender.send(event).await;
                        }
                    }
                }
            }
        };
        let stdout = stdout.map(|s| Box::new(s) as Box<dyn AsyncRead + Unpin + Send>);
        let stderr = stderr.map(|s| Box::new(s) as Box<dyn AsyncRead + Unpin + Send>);
        let ((), (), status) =
            tokio::join!(forward(stdout, true), forward(stderr, false), child.wait());
        // Exited and reaped: nothing of ours is left to kill, and the pid
        // may soon belong to something else.
        if let Some(group) = reaper_group.lock().unwrap().take() {
            group.release();
        }
        let (status, signal) = match status {
            Ok(status) => (status.code(), exit_signal(&status)),
            Err(_) => (None, None),
        };
        let _ = sender.send(Event::Exit { status, signal }).await;
    });
    Ok(Spawned {
        pid,
        events,
        stdin,
        group,
    })
}

#[cfg(unix)]
pub(crate) fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
pub(crate) fn exit_signal(_: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// Keep at most `limit` bytes; keep draining after that so the child is never
/// blocked on a full pipe while it is being killed.
async fn capture(
    reader: Option<impl AsyncRead + Unpin>,
    limit: usize,
    stream: u8,
    overflow: &AtomicU8,
    tripped: &tokio::sync::Notify,
) -> Vec<u8> {
    let Some(mut reader) = reader else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    let mut full = false;
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if full {
            continue;
        }
        let room = limit - bytes.len();
        if n > room {
            bytes.extend_from_slice(&chunk[..room]);
            full = true;
            let _ = overflow.compare_exchange(0, stream, Ordering::AcqRel, Ordering::Acquire);
            tripped.notify_one();
        } else {
            bytes.extend_from_slice(&chunk[..n]);
        }
    }
    bytes
}

/// Write the input, then close stdin. A child that exits without reading it is
/// not an error.
async fn feed(stdin: Option<tokio::process::ChildStdin>, input: Option<Vec<u8>>) {
    let Some(mut stdin) = stdin else { return };
    if let Some(input) = input {
        let _ = stdin.write_all(&input).await;
    }
    drop(stdin);
}

/// Signal names and numbers of this platform, as Node's `os.constants.signals`.
pub fn signals() -> &'static [(&'static str, i32)] {
    #[cfg(unix)]
    {
        &SIGNALS
    }
    #[cfg(not(unix))]
    {
        &[]
    }
}

#[cfg(unix)]
static SIGNALS: [(&str, i32); 31] = [
    ("SIGHUP", libc::SIGHUP),
    ("SIGINT", libc::SIGINT),
    ("SIGQUIT", libc::SIGQUIT),
    ("SIGILL", libc::SIGILL),
    ("SIGTRAP", libc::SIGTRAP),
    ("SIGABRT", libc::SIGABRT),
    ("SIGIOT", libc::SIGIOT),
    ("SIGBUS", libc::SIGBUS),
    ("SIGFPE", libc::SIGFPE),
    ("SIGKILL", libc::SIGKILL),
    ("SIGUSR1", libc::SIGUSR1),
    ("SIGSEGV", libc::SIGSEGV),
    ("SIGUSR2", libc::SIGUSR2),
    ("SIGPIPE", libc::SIGPIPE),
    ("SIGALRM", libc::SIGALRM),
    ("SIGTERM", libc::SIGTERM),
    ("SIGCHLD", libc::SIGCHLD),
    ("SIGCONT", libc::SIGCONT),
    ("SIGSTOP", libc::SIGSTOP),
    ("SIGTSTP", libc::SIGTSTP),
    ("SIGTTIN", libc::SIGTTIN),
    ("SIGTTOU", libc::SIGTTOU),
    ("SIGURG", libc::SIGURG),
    ("SIGXCPU", libc::SIGXCPU),
    ("SIGXFSZ", libc::SIGXFSZ),
    ("SIGVTALRM", libc::SIGVTALRM),
    ("SIGPROF", libc::SIGPROF),
    ("SIGWINCH", libc::SIGWINCH),
    ("SIGIO", libc::SIGIO),
    ("SIGSYS", libc::SIGSYS),
    ("SIGPWR", PWR),
];

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
const PWR: i32 = libc::SIGPWR;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const PWR: i32 = -1;

/// The canonical name of a signal number.
pub fn signal_name(signal: i32) -> Option<&'static str> {
    signals()
        .iter()
        .find(|(name, number)| *number == signal && *name != "SIGIOT")
        .map(|(name, _)| *name)
}

/// Node's error code for an OS error number, such as `ENOENT`.
pub fn errno_code(errno: i32) -> String {
    #[cfg(unix)]
    {
        let known = [
            ("EPERM", libc::EPERM),
            ("ENOENT", libc::ENOENT),
            ("EINTR", libc::EINTR),
            ("EIO", libc::EIO),
            ("E2BIG", libc::E2BIG),
            ("ENOEXEC", libc::ENOEXEC),
            ("EAGAIN", libc::EAGAIN),
            ("ENOMEM", libc::ENOMEM),
            ("EACCES", libc::EACCES),
            ("EFAULT", libc::EFAULT),
            ("ENOTDIR", libc::ENOTDIR),
            ("EISDIR", libc::EISDIR),
            ("EINVAL", libc::EINVAL),
            ("ENFILE", libc::ENFILE),
            ("EMFILE", libc::EMFILE),
            ("ETXTBSY", libc::ETXTBSY),
            ("EPIPE", libc::EPIPE),
            ("ENAMETOOLONG", libc::ENAMETOOLONG),
            ("ELOOP", libc::ELOOP),
            ("ENOBUFS", libc::ENOBUFS),
            ("ETIMEDOUT", libc::ETIMEDOUT),
        ];
        if let Some((name, _)) = known.iter().find(|(_, number)| *number == errno) {
            return (*name).to_owned();
        }
    }
    format!("Unknown system error -{errno}")
}

/// `ETIMEDOUT` and `ENOBUFS`, which synchronous Node APIs report for a timeout
/// and an overflow.
pub fn errno_numbers() -> (i32, i32) {
    #[cfg(unix)]
    {
        (libc::ETIMEDOUT, libc::ENOBUFS)
    }
    #[cfg(not(unix))]
    {
        (110, 105)
    }
}

#[cfg(test)]
mod tests;
