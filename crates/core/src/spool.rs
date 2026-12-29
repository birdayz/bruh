//! The spool of a supervised command (RFC 0035, the *detached* effect class).
//!
//! A local `bash` command does not run as a child bruh waits on through pipes:
//! those die with bruh. It runs under [`SUPERVISOR`], a tiny POSIX `sh` that
//! leads the command's process group and writes everything a later bruh needs
//! into a directory, the *spool*, `<journal>.calls/<call id>/`:
//!
//! - `stdout`, `stderr`: the command's output, as it is produced;
//! - `pid`: the supervisor's pid, which is its process group, written before
//!   the command starts;
//! - `exit`: the command's exit status, written atomically (temp file, then
//!   `mv`) when it ends.
//!
//! bruh creates the directory before it starts the supervisor, so a call with
//! no spool provably never started *here*; it may have run on a computer, so
//! recovery answers a started detached call without one as lost
//! ([`ran_here`], `durable::Recover::of`). A call whose spool has no `exit` and no
//! live supervisor was cut off: it may have partly run, and is reported so
//! rather than run again. The exception to all of this is a call whose output
//! is withheld (it runs with secrets): it keeps no spool, so recovery answers
//! it as lost though it ran here. A tool reads the output by tailing the files
//! ([`Tail`]) instead of pipes, which is why a restart does not lose it.
//!
//! A background task (`background: true`) keeps its spool beside its call's,
//! at `<journal>.calls/<call dir>.task/` ([`task_dir_name`]), because the
//! call's result is only the task's receipt. A command moved to the
//! background after its foreground wait stays in its call's spool. A nested
//! job uses the disjoint `.job-<key>` namespace for either wait mode.
//!
//! The directory is not removed when the result is returned: the result must
//! survive until the journal has it. [`collect`] removes the spools of calls
//! whose results are journaled, except one an unsettled background task still
//! runs in; [`collect_dirs`] removes the spools of background tasks once
//! their `TaskSettled` fact is journaled. The whole `.calls` directory goes
//! with its session ([`remove_all`]). Without a session (or a call id) the spool
//! is a temporary directory that is removed with its [`Spool`].
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, ReadBuf};

use crate::process::Journal;

/// POSIX sh, as the crash reaper is, so it needs no entry point in whichever
/// binary embeds core. Run as `sh -c SUPERVISOR bruh-supervisor <spool> <argv…>`
/// in its own process group, the script source of its command on stdin, which it
/// moves to fd 9, leaving stdin at `/dev/null` (the bash tool's
/// `SOURCE_TO_FD9`). It sets up the spool — the pumps below, and
/// `pid`, written before the command starts — and then *becomes* the command
/// (`exec`), so the process group is led by the shell itself and `$$` is the
/// group id, as when bruh spawned it directly. The command's script writes
/// `exit` when it ends (see `supervised_script` in the bash tool). The wrapper
/// is not the parent of anything but its pumps: it does not outlive its `exec`.
///
/// The command's output reaches the files through two `cat` pumps on named
/// pipes rather than directly. A pipe is what the command always had: it
/// ends when every process that holds it is gone (a daemon the command left
/// behind keeps it), it is not subject to the command's own `ulimit -f`, and
/// the pump, not the command, holds the file, which is how a tail knows the
/// output is complete. A pump opens its file before the pipe: the command cannot
/// start writing until a pump has the pipe open, so the file is held from the
/// first byte to the last.
pub const SUPERVISOR: &str = r#"d=$1; shift
if mkfifo "$d/out" "$d/err" 2>/dev/null; then
  cat >"$d/stdout" <"$d/out" &
  p=$!
  cat >"$d/stderr" <"$d/err" &
  p="$p $!"
  trap 'kill $p 2>/dev/null' EXIT
  echo $$ > "$d/pid.tmp" && mv "$d/pid.tmp" "$d/pid"
  exec "$@" 9<&0 </dev/null >"$d/out" 2>"$d/err"
fi
echo $$ > "$d/pid.tmp" && mv "$d/pid.tmp" "$d/pid"
exec "$@" 9<&0 </dev/null >"$d/stdout" 2>"$d/stderr"
"#;

/// How often a tail that has caught up looks again.
const POLL: Duration = Duration::from_millis(25);

/// How often, once a command has ended, a tail looks for processes that still
/// hold its output open.
const HELD_POLL: Duration = Duration::from_millis(100);

/// The directory holding the spools of the calls of the session journal at
/// `journal`.
pub fn calls_dir(journal: &Path) -> PathBuf {
    let mut name = journal.as_os_str().to_owned();
    name.push(".calls");
    PathBuf::from(name)
}

/// A call id as one directory name. Injective for short ids; a long one is cut
/// and carries a hash of the whole.
pub fn dir_name(call_id: &str) -> String {
    use std::fmt::Write;
    let mut name = String::new();
    for byte in call_id.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            name.push(byte as char);
        } else {
            let _ = write!(name, "%{byte:02x}");
        }
    }
    if name.is_empty() {
        name.push('_');
    }
    if name.len() > 100 {
        let hash = call_id.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
        // Only ASCII is left, so any cut is on a character boundary.
        name.truncate(100);
        let _ = write!(name, "~{hash:016x}");
    }
    name
}

/// Whether call `call_id` provably ran on this machine under a supervisor:
/// its own spool or its task's is in the `.calls` of the journal at
/// `journal`. No spool does not prove the call never ran: it may have run on a
/// computer the agent was attached to, or here with secrets, which keeps none.
/// Recovery answers both as lost.
pub fn ran_here(journal: &Path, call_id: &str) -> bool {
    let calls = calls_dir(journal);
    task_spools(call_id)
        .iter()
        .any(|dir| calls.join(dir).exists())
}

/// The directory name of the spool of the background task call `call_id`
/// started: `<call dir>.task`. Not the call's own spool, which is collected
/// once the call's result (the task's receipt) is journaled while the task
/// may still run. [`dir_name`] never produces a `.`, so it cannot be any
/// call's own.
pub fn task_dir_name(call_id: &str) -> String {
    format!("{}.task", dir_name(call_id))
}

/// The spools a background task of call `call_id` may use: the call's own
/// (a command moved to the background after its foreground wait) and the
/// task's (`background: true`).
pub fn task_spools(call_id: &str) -> [String; 2] {
    [dir_name(call_id), task_dir_name(call_id)]
}

/// Recovery must be able to distinguish the spool's original supervisor from
/// an unrelated process that reused its PID.
#[cfg(target_os = "linux")]
pub(crate) const NESTED_RECOVERY: bool = true;
// Without a supervisor identity check, PID reuse is not safe to adopt.
#[cfg(not(target_os = "linux"))]
pub(crate) const NESTED_RECOVERY: bool = false;

/// Nested job keys live outside the direct call and direct task namespaces.
pub(crate) fn nested_dir_name(job: &str) -> String {
    format!(".job-{}", dir_name(job))
}

/// What an earlier run of a call left behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// Nothing: the call never started.
    Fresh,
    /// It ran to the end, with this exit status.
    Exited(i32),
    /// Its supervisor, the leader of this process group, is still running it.
    Alive(i32),
    /// Started, never finished and no longer running: cut off.
    CutOff,
}

/// Where one call's supervised command keeps its state.
pub struct Spool {
    dir: PathBuf,
    durable: bool,
    /// The temporary directory of a spool that is not durable.
    _temp: Option<tempfile::TempDir>,
}

impl Spool {
    /// The spool for the call `journal` is running: durable, beside the
    /// session's journal, when it has both the journal and a call; otherwise a
    /// temporary directory, so a command with no session behaves as it always
    /// did. `None` when not even that can be made.
    pub fn for_call(journal: &Journal) -> Option<Spool> {
        Self::named(journal, dir_name)
    }

    /// The spool of the background task the call `journal` is running
    /// started ([`task_dir_name`]), as [`Spool::for_call`] otherwise.
    pub fn for_task(journal: &Journal) -> Option<Spool> {
        Self::named(journal, task_dir_name)
    }

    fn named(journal: &Journal, name: fn(&str) -> String) -> Option<Spool> {
        let dir_name = journal
            .nested_job()
            .map(nested_dir_name)
            .or_else(|| journal.call().map(name));
        if let (Some(path), Some(dir_name)) = (journal.path(), dir_name) {
            let mut dir = calls_dir(path);
            // Absolute: it is also a command-line argument other bruhs
            // compare against, and the key of the /proc scan.
            if let Some(parent) = dir.parent().and_then(|p| p.canonicalize().ok())
                && let Some(name) = dir.file_name()
            {
                dir = parent.join(name);
            }
            return Some(Spool {
                dir: dir.join(dir_name),
                durable: true,
                _temp: None,
            });
        }
        let temp = tempfile::Builder::new()
            .prefix("bruh-spool-")
            .tempdir()
            .ok()?;
        let dir = temp.path().canonicalize().ok()?;
        Some(Spool {
            dir,
            durable: false,
            _temp: Some(temp),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the spool outlives this call, so an earlier run's may be here.
    pub fn durable(&self) -> bool {
        self.durable
    }

    /// What an earlier run of this call left.
    pub fn found(&self) -> Found {
        found(&self.dir)
    }

    /// Create the directory, and the output files so a tail can open them
    /// before the supervisor has. Fails if a durable spool is already there:
    /// two runs of one call must not share it.
    pub fn prepare(&self) -> io::Result<()> {
        if self.durable {
            if let Some(parent) = self.dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&self.dir)?;
        }
        for name in ["stdout", "stderr"] {
            std::fs::File::create(self.dir.join(name))?;
        }
        Ok(())
    }

    /// Open one of the output files for tailing, given the supervisor's
    /// process group when there is one still running it.
    ///
    /// `own`: the supervisor is a child of this process, so its group is
    /// simply there or not. Otherwise (a reattached call) the pid may have been
    /// reused, and it must also still be the supervisor of this spool.
    pub(crate) fn tail(&self, name: &str, pgid: Option<i32>, own: bool) -> io::Result<Tail> {
        let path = self.dir.join(name);
        // What holds the output open: the pump on the file, and whatever still
        // writes to the pipe it reads, which outlives a pump that was killed.
        let fifo = self.dir.join(if name == "stdout" { "out" } else { "err" });
        Ok(Tail {
            file: std::fs::File::open(&path)?,
            dir: self.dir.clone(),
            paths: [path, fifo],
            pgid,
            own,
            done: false,
            last_scan: None,
            sleep: Box::pin(tokio::time::sleep(Duration::ZERO)),
        })
    }
}

/// What the spool at `dir` says about its call.
pub fn found(dir: &Path) -> Found {
    if !dir.exists() {
        return Found::Fresh;
    }
    if let Some(code) = read_exit(dir) {
        return Found::Exited(code);
    }
    match read_pid(dir) {
        Some(pgid) if supervisor_alive(pgid, dir) => Found::Alive(pgid),
        _ => Found::CutOff,
    }
}

pub(crate) fn read_exit(dir: &Path) -> Option<i32> {
    std::fs::read_to_string(dir.join("exit"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn read_pid(dir: &Path) -> Option<i32> {
    std::fs::read_to_string(dir.join("pid"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Whether `pgid` is still the supervisor of the spool at `dir`. A pid that
/// has since been reused by something else is not: on Linux the supervisor is
/// recognised by its command line, whose argv names its spool.
#[cfg(target_os = "linux")]
pub(crate) fn supervisor_alive(pgid: i32, dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if pgid <= 1 || unsafe { libc::getpgid(pgid) } != pgid {
        return false;
    }
    std::fs::read(format!("/proc/{pgid}/cmdline")).is_ok_and(|argv| {
        let dir = dir.as_os_str().as_bytes();
        argv.split(|&byte| byte == 0).any(|arg| arg == dir)
    })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn supervisor_alive(pgid: i32, _dir: &Path) -> bool {
    crate::process::group_exists(pgid)
}

/// Whether a process other than this one has any of `paths` open. Only Linux can say;
/// elsewhere nothing is ever held, and a command that left something running
/// is not noticed.
#[cfg(target_os = "linux")]
fn held(paths: &[PathBuf]) -> bool {
    let me = std::process::id().to_string();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return false;
    };
    procs.flatten().any(|process| {
        let name = process.file_name();
        let name = name.to_string_lossy();
        if name == me || !name.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        std::fs::read_dir(process.path().join("fd")).is_ok_and(|fds| {
            fds.flatten()
                .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| paths.contains(&target)))
        })
    })
}

#[cfg(not(target_os = "linux"))]
fn held(_paths: &[PathBuf]) -> bool {
    false
}

/// Who holds the spool at `dir`'s output open: the pids of its output pumps
/// (`cat`s reading a pipe into a file, which open the pipe read-only), and
/// whether anything holds a pipe for writing (the command, or what it left
/// running with its output). Without the pipes (the supervisor fell back to
/// writing the files directly) whoever holds a file is a writer.
#[cfg(target_os = "linux")]
fn holders(dir: &Path) -> (Vec<i32>, bool) {
    let fifos = [dir.join("out"), dir.join("err")];
    let files = [dir.join("stdout"), dir.join("stderr")];
    let piped = fifos.iter().all(|fifo| fifo.exists());
    let me = std::process::id();
    let (mut pumps, mut writer) = (Vec::new(), false);
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return (pumps, writer);
    };
    for process in procs.flatten() {
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
            .filter(|pid| *pid != me)
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(process.path().join("fd")) else {
            continue;
        };
        let mut pump = false;
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            if fifos.contains(&target) {
                // O_ACCMODE of the descriptor: 0 is read-only.
                let flags =
                    std::fs::read_to_string(process.path().join("fdinfo").join(fd.file_name()))
                        .ok()
                        .and_then(|info| {
                            info.lines()
                                .find_map(|line| line.strip_prefix("flags:"))
                                .and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok())
                        });
                match flags {
                    Some(flags) if flags & 3 == 0 => pump = true,
                    Some(_) => writer = true,
                    // Closed between the link and its fdinfo: a pump that
                    // finished, not a writer.
                    None => {}
                }
            } else if files.contains(&target) {
                if piped {
                    pump = true;
                } else {
                    writer = true;
                }
            }
        }
        if pump {
            pumps.push(pid as i32);
        }
    }
    (pumps, writer)
}

/// Whether nothing the command left running holds the spool at `dir`'s
/// output: at most its own output pumps, still copying what it wrote, or
/// nothing at all and only the reading has yet to catch up. Something left
/// running holds a pipe for writing. Only Linux can tell; elsewhere this
/// says no, and a slow drain counts as something left running, as before.
#[cfg(target_os = "linux")]
pub(crate) fn nothing_left_running(dir: &Path) -> bool {
    !holders(dir).1
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn nothing_left_running(_dir: &Path) -> bool {
    false
}

/// The output pumps of the spool at `dir`, for tests to wait until they are
/// attached and to stop them as a busy machine would.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn pump_pids(dir: &Path) -> Vec<i32> {
    holders(dir).0
}

/// One of a supervised command's output files, read as it grows: the
/// counterpart of a pipe, which ends when the command has ended and nothing it
/// started still holds the output open. The same end here, so a command that
/// left a server running returns, and a server that kept the output is
/// noticed, as with pipes.
pub(crate) struct Tail {
    file: std::fs::File,
    dir: PathBuf,
    paths: [PathBuf; 2],
    pgid: Option<i32>,
    own: bool,
    /// The command has ended and nothing holds the file: what is left is all.
    done: bool,
    last_scan: Option<Instant>,
    sleep: Pin<Box<tokio::time::Sleep>>,
}

impl Tail {
    /// The spool this file is in.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the command that writes this file has ended and nothing holds
    /// it open any more.
    fn finished(&mut self) -> bool {
        // Not the command line for a child of ours: right after `spawn` returns
        // it may still read empty, which would look like a supervisor already
        // gone.
        let alive = |pgid: i32| {
            if self.own {
                crate::process::group_exists(pgid)
            } else {
                supervisor_alive(pgid, &self.dir)
            }
        };
        let ended = read_exit(&self.dir).is_some() || self.pgid.is_none_or(|pgid| !alive(pgid));
        if !ended {
            return false;
        }
        if self
            .last_scan
            .is_some_and(|scanned| scanned.elapsed() < HELD_POLL)
        {
            return false;
        }
        self.last_scan = Some(Instant::now());
        !held(&self.paths)
    }
}

impl AsyncRead for Tail {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            let read = this.file.read(buf.initialize_unfilled())?;
            if read > 0 {
                buf.advance(read);
                return Poll::Ready(Ok(()));
            }
            if this.done {
                return Poll::Ready(Ok(()));
            }
            // Looked at before the read that follows, so what was written
            // between the last read and the end is not missed.
            if this.finished() {
                this.done = true;
                continue;
            }
            if this.sleep.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            this.sleep
                .as_mut()
                .reset(tokio::time::Instant::now() + POLL);
        }
    }
}

/// Remove the spools of these calls, whose results the journal now has. A
/// spool whose supervisor is still running is left. Returns how many went.
pub fn collect(journal: &Path, call_ids: &[String]) -> usize {
    let dirs: Vec<String> = call_ids.iter().map(|id| dir_name(id)).collect();
    let before = dirs
        .iter()
        .filter(|dir| calls_dir(journal).join(dir).exists())
        .count();
    before - collect_dirs(journal, &dirs).len()
}

/// Remove the spools named `dirs` (directory names, as [`dir_name`] and
/// [`task_dir_name`] make them) whose calls or tasks the journal has
/// settled. Returns those left because their supervisor still runs: a
/// command that is being stopped, to be collected later.
pub fn collect_dirs(journal: &Path, dirs: &[String]) -> Vec<String> {
    let calls = calls_dir(journal);
    dirs.iter()
        .filter(|name| {
            let dir = calls.join(name);
            match found(&dir) {
                Found::Fresh => false,
                Found::Alive(_) => true,
                _ => std::fs::remove_dir_all(&dir).is_err(),
            }
        })
        .cloned()
        .collect()
}

/// Remove every spool of the session at `journal`, as deleting it does. A
/// supervisor still running is not stopped: it writes into files that are gone.
pub fn remove_all(journal: &Path) {
    let _ = std::fs::remove_dir_all(calls_dir(journal));
}

#[cfg(all(test, unix))]
mod tests;
