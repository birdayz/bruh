//! How the process ends: the signals that end it, the deadlines on its
//! teardown, and its exit status. See `docs/specs/lifecycle.md`.
//!
//! Every way out runs the same teardown: the frontend returning, `SIGTERM`,
//! `SIGHUP` (the terminal closed), `SIGINT` and `SIGQUIT`. Without a handler
//! each of those would end bruh on the spot, and the commands it runs — each
//! in its own process group, so the terminal's hangup never reaches them —
//! would be left running with nobody to collect them.
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

/// The whole graceful teardown after the frontend has stopped. Past it,
/// everything still owned is killed and the process exits anyway.
pub const TEARDOWN: Duration = Duration::from_secs(10);

/// What the runtime may take, after teardown, to drop the tasks still in it
/// (whose guards kill what they own) and join its blocking threads. A
/// blocking job that never returns cannot hold the exit past this.
pub const RUNTIME_SHUTDOWN: Duration = Duration::from_secs(2);

static SIGNALLED: AtomicI32 = AtomicI32::new(0);

/// The signal that ended bruh, if one did.
pub fn signalled() -> Option<i32> {
    match SIGNALLED.load(Ordering::Acquire) {
        0 => None,
        signal => Some(signal),
    }
}

/// Make `signal` the reason the session ended: the exit status reports it.
/// Interactive frontends do; a server treats a signal as its normal stop.
pub fn record(signal: i32) {
    let _ = SIGNALLED.compare_exchange(0, signal, Ordering::AcqRel, Ordering::Acquire);
}

/// What a terminal that owns its work (on its embedded host) or the plain
/// line reader does with its running turns when `signal`
/// ends it. A closed terminal and `SIGTERM` are not the human asking to stop:
/// the turns are suspended, still running in their journals, for a daemon or
/// `bruh --resume` to continue. `SIGINT` and `SIGQUIT` are, and stop them.
#[cfg(unix)]
pub fn suspends(signal: i32) -> bool {
    use tokio::signal::unix::SignalKind;
    signal == SignalKind::hangup().as_raw_value()
        || signal == SignalKind::terminate().as_raw_value()
}

#[cfg(not(unix))]
pub fn suspends(_signal: i32) -> bool {
    false
}

/// Whether the terminal went away, so there is nobody to print to.
pub fn hung_up() -> bool {
    #[cfg(unix)]
    {
        signalled() == Some(tokio::signal::unix::SignalKind::hangup().as_raw_value())
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// The signals that end bruh, listened for from before the frontend starts.
pub struct Signals {
    #[cfg(unix)]
    streams: [(i32, tokio::signal::unix::Signal); 4],
}

impl Signals {
    pub fn install() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let stream =
                |kind: SignalKind| Ok::<_, std::io::Error>((kind.as_raw_value(), signal(kind)?));
            Ok(Self {
                streams: [
                    stream(SignalKind::terminate())?,
                    stream(SignalKind::hangup())?,
                    stream(SignalKind::interrupt())?,
                    stream(SignalKind::quit())?,
                ],
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    /// The next one to arrive.
    pub async fn recv(&mut self) -> i32 {
        #[cfg(unix)]
        let signal = {
            let [(term, a), (hup, b), (int, c), (quit, d)] = &mut self.streams;
            tokio::select! {
                _ = a.recv() => *term,
                _ = b.recv() => *hup,
                _ = c.recv() => *int,
                _ = d.recv() => *quit,
            }
        };
        #[cfg(not(unix))]
        let signal = {
            let _ = tokio::signal::ctrl_c().await;
            2
        };
        signal
    }

    /// Whether `signal` is the hangup this listens for.
    fn is_hangup(&self, signal: i32) -> bool {
        #[cfg(unix)]
        {
            self.streams[1].0 == signal
        }
        #[cfg(not(unix))]
        {
            let _ = signal;
            false
        }
    }

    /// From now on — teardown has begun — a signal means "now": kill every
    /// process group still owned and exit without waiting for the rest.
    ///
    /// A hangup is not one: nobody sends it twice to hurry bruh along. A
    /// terminal that closes hangs up the session leader and the foreground
    /// process group, and bruh can be both, so one closed terminal can deliver
    /// two `SIGHUP`s, and the second must not cut short the grace the first
    /// one's teardown gives.
    pub fn arm_hard_exit(self) {
        self.arm(false);
    }

    /// [`arm_hard_exit`](Self::arm_hard_exit) for the terminal frontends (the
    /// TUI on its embedded host, plain and one-shot modes),
    /// whose teardown may have begun because their terminal closed.
    ///
    /// A hangup that arrives while no signal has ended bruh yet is that closed
    /// terminal reported late: the frontend noticed it first (its keys ended,
    /// a write failed) and returned before the `SIGHUP` was handled, which
    /// macOS's ptys make common. It becomes the reason bruh ended, as if it
    /// had come first: exit `128 + SIGHUP`, no resume hint on a terminal
    /// that is gone.
    pub fn arm_terminal_hard_exit(self) {
        self.arm(true);
    }

    fn arm(mut self, terminal: bool) {
        tokio::spawn(async move {
            let signal = loop {
                let signal = self.recv().await;
                if self.is_hangup(signal) {
                    if terminal {
                        record(signal);
                    }
                    continue;
                }
                break signal;
            };
            bruh_core::process::kill_all();
            std::process::exit(128 + signal);
        });
    }
}

/// From now on the process ends within `limit`, whatever teardown is doing:
/// a thread outside the runtime kills every process group still owned and
/// exits. Covers what a deadline on a future cannot — a `Drop` that blocks, a
/// runtime that no longer polls.
pub fn watchdog(limit: Duration) {
    let _ = std::thread::Builder::new()
        .name("bruh-exit-watchdog".into())
        .spawn(move || {
            std::thread::sleep(limit);
            bruh_core::process::kill_all();
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "bruh: teardown took over {limit:?}; exiting"
            );
            std::process::exit(signalled().map_or(1, |signal| 128 + signal));
        });
}

/// Everything teardown may take, start to exit, before [`watchdog`] ends it.
pub const EXIT_LIMIT: Duration = Duration::from_secs(15);

/// An exit status a command chose, already explained on stderr: `bruh review`'s
/// verdict statuses. Not an error report.
#[derive(Debug)]
pub struct Exit(pub u8);

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit status {}", self.0)
    }
}

impl std::error::Error for Exit {}

/// The status for how the program ended: `128 + n` after signal `n`, as a
/// shell reports a process that signal killed.
pub fn exit_code(result: anyhow::Result<()>) -> std::process::ExitCode {
    if let Some(signal) = signalled() {
        return std::process::ExitCode::from((128 + signal).clamp(0, 255) as u8);
    }
    if let Err(error) = &result
        && let Some(Exit(status)) = error.downcast_ref::<Exit>()
    {
        return std::process::ExitCode::from(*status);
    }
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "Error: {error:?}");
            std::process::ExitCode::FAILURE
        }
    }
}
