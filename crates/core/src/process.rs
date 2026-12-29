//! Ownership of the processes bruh starts.
//!
//! Every child that runs a command leads its own process group, so one signal
//! to `-pgid` reaches the shell, the build it launched and that build's
//! compilers. A [`Group`] owns one such group: dropping it kills the group
//! (`SIGKILL`, the hard safety net that also runs on cancellation and during a
//! panic's unwinding), [`Group::terminate`] ends it gracefully, and
//! [`Group::release`] gives it up once its leader has exited on its own.
//!
//! Groups are adopted into a [`Scope`]: the operation table of the agent whose
//! work started them (set as a task-local around that work), or the
//! process-wide root scope. [`Scope::terminate`] is the graceful phase of an
//! owner's shutdown — `SIGTERM` to every group it owns, a bounded wait, then
//! `SIGKILL` for whatever is left — and closes the scope, so a turn still
//! running during that grace cannot start anything that outlives it.
//!
//! Nothing in-process survives `SIGKILL` of bruh itself. For that, every live
//! group is also reported to a reaper: a tiny `sh` in its own process group
//! that reads `+pgid`/`-pgid` lines from a pipe only bruh holds. When bruh dies
//! for any reason the pipe reaches end-of-file and the reaper terminates the
//! groups still listed (`SIGTERM`, then `SIGKILL` after [`GRACE`]). On a normal
//! exit the list is already empty. See `docs/specs/lifecycle.md`.
//!
//! A group can also be *detached* (RFC 0035): a `bash` command run under the
//! supervisor in [`crate::spool`] with a durable spool (beside a session
//! journal, named by a call of the agent) keeps running when bruh goes away and
//! is reattached by call id. One with a temporary spool (no session, or a
//! command a script started) is an ordinary group. A detached group is owned like any other — a stop, a
//! cancelled task, a closed session, a one-shot exit and a crash (the reaper)
//! all kill it — with one exception that makes it survive: once
//! [`suspend_detached`] has been called (a host handing its work to the next
//! one), graceful teardown, dropping its guard and the reaper leave it running.
//! A crash kills it like anything else; its spool then says how far it got.
//!
//! A [`Journal`] travels the same way as a [`Scope`]: the session journal of
//! the agent whose work is running, which every command it starts is told in
//! [`SESSION_ENV`].
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

pub mod oom;

/// How long a graceful shutdown waits after its first signal before `SIGKILL`.
pub const GRACE: Duration = Duration::from_secs(2);

/// How often a graceful wait checks whether its groups have gone.
const POLL: Duration = Duration::from_millis(20);

tokio::task_local! {
    static SCOPE: Scope;
    static JOURNAL: Journal;
    static REATTACHED: std::cell::RefCell<Option<Group>>;
}

/// The environment variable naming the journal of the agent whose tool started
/// a command. See `docs/specs/core-tools.md#bash`.
pub const SESSION_ENV: &str = "BRUH_SESSION";

/// Local working storage belonging to the captured session, when available.
pub const SCRATCH_ENV: &str = "BRUH_SCRATCH";

/// A particular invocation's result, shared by work it admits. This is not
/// keyed on a call ID: a provider can reuse an ID in a later response.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResultGate(Arc<AtomicBool>);

impl ResultGate {
    pub(crate) fn release(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub(crate) fn ready(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

impl PartialEq for ResultGate {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ResultGate {}

/// The session journal of the agent whose work runs in this task, if it has one.
///
/// Entered by the agent around its tool calls and carried like a [`Scope`]
/// into the operations they become, so a command started in the foreground, in
/// the background or from inside a coordinator names the journal of the agent
/// that asked for it — a created agent's own, not the root's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Journal {
    path: Option<Arc<Path>>,
    scratchpad: Option<Arc<Path>>,
    /// The tool call whose work this is, for a tool that reattaches to what an
    /// earlier run of the same call started. Set only around a call the agent
    /// made itself: a call a script makes is part of the script's call, and
    /// sharing its id would make two commands one.
    call: Option<Arc<str>>,
    nested_job: Option<Arc<str>>,
    reattach_only: bool,
    /// The agent invocation whose result this work's outcome reaches: the
    /// call itself, or the script whose host call this is. Unlike `call` it
    /// is kept for a script's calls, which can settle tasks (see `task`).
    result_gate: Option<ResultGate>,
}

impl Journal {
    pub fn new(path: Option<&Path>) -> Self {
        Self {
            path: path.map(Arc::from),
            scratchpad: None,
            call: None,
            nested_job: None,
            reattach_only: false,
            result_gate: None,
        }
    }

    /// This journal as seen by the work of tool call `id`.
    pub fn with_call(mut self, id: &str) -> Self {
        self.call = Some(Arc::from(id));
        self
    }

    /// This journal as seen by work that is not itself a call of the agent.
    pub fn without_call(mut self) -> Self {
        self.call = None;
        self
    }

    pub(crate) fn with_result_gate(mut self, gate: Option<ResultGate>) -> Self {
        self.result_gate = gate;
        self
    }

    pub(crate) fn result_gate(&self) -> Option<&ResultGate> {
        self.result_gate.as_ref()
    }

    /// Give a nested command its own spool identity, keeping the result gate.
    pub(crate) fn with_nested_job(mut self, job: &str) -> Self {
        self.call = None;
        self.nested_job = Some(Arc::from(job));
        self
    }

    pub(crate) fn nested_job(&self) -> Option<&str> {
        self.nested_job.as_deref()
    }

    pub(crate) fn reattaching(mut self) -> Self {
        self.reattach_only = true;
        self
    }

    pub(crate) fn reattach_only(&self) -> bool {
        self.reattach_only
    }

    /// The agent's tool call this work belongs to, if it is one.
    pub fn call(&self) -> Option<&str> {
        self.call.as_deref()
    }

    /// Capture prepared storage together with the journal, never at execution
    /// time from mutable frontend state.
    pub fn with_scratchpad(mut self, scratchpad: Option<&Path>) -> Self {
        self.scratchpad = scratchpad.map(Arc::from);
        self
    }

    pub fn scratchpad(&self) -> Option<&Path> {
        self.scratchpad.as_deref()
    }

    /// The journal work in this task belongs to; none outside an agent's work.
    ///
    /// A task-local, so it is *not* inherited by `tokio::spawn` or a `JoinSet`:
    /// capture it before spawning and carry it across with [`Journal::enter`].
    pub fn current() -> Journal {
        JOURNAL.try_with(Journal::clone).unwrap_or_default()
    }

    /// Run `fut` with this as its [`Journal::current`].
    pub fn enter<F: Future>(self, fut: F) -> impl Future<Output = F::Output> {
        JOURNAL.scope(self, fut)
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Tell `cmd` this journal in [`SESSION_ENV`], or remove the variable when
    /// there is none: one inherited from an enclosing bruh names another
    /// agent's journal.
    pub fn apply(&self, cmd: &mut tokio::process::Command) {
        match self.path() {
            Some(path) => cmd.env(SESSION_ENV, path),
            None => cmd.env_remove(SESSION_ENV),
        };
        match self.scratchpad() {
            Some(path) => cmd.env(SCRATCH_ENV, path),
            None => cmd.env_remove(SCRATCH_ENV),
        };
    }
}

/// Set once the process is shutting down in a way that should leave detached
/// groups running: an executor handing its sessions over, or an upgrade.
static SUSPENDED: AtomicBool = AtomicBool::new(false);

/// The detached groups currently owned, whichever scope adopted them.
static DETACHED: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

/// From now on, graceful teardown ([`Scope::terminate`], [`shutdown`]), the
/// hard kill ([`kill_all`]) and dropping a guard leave detached groups
/// running with their spool, for a later bruh to reattach. Everything else is
/// torn down as before. Call before teardown; without it a detached group is
/// killed like any other. One-way: the process is on its way out.
pub fn suspend_detached() {
    SUSPENDED.store(true, Ordering::Release);
    // The reaper would kill them when this process exits; they are no longer
    // its to reap.
    for pgid in DETACHED.lock().unwrap().iter() {
        reaper::send(b'-', *pgid);
    }
}

/// Whether [`suspend_detached`] has been called.
pub fn detached_suspended() -> bool {
    SUSPENDED.load(Ordering::Acquire)
}

fn is_detached(pgid: i32) -> bool {
    DETACHED.lock().unwrap().contains(&pgid)
}

/// Make `cmd` lead its own process group. Call before spawning, then adopt the
/// child's pid with [`Group::adopt`] with no await point in between.
///
/// It is also made the out-of-memory killer's first choice over bruh
/// ([`oom::prefer`]).
///
/// `kill_on_drop` as well: on platforms without process groups it at least
/// kills the direct child.
///
/// The child starts with every signal at its default disposition, as libuv
/// (and so Node's `child_process`) does. A group is stopped by signalling it
/// (`SIGINT` at a one-shot's end, a caller's kill signal on a timeout), and a
/// signal ignored when bruh was started — a shell's background job ignores
/// `SIGINT` and `SIGQUIT` — would otherwise stay ignored in every child,
/// turning each graceful stop into a `SIGKILL` after the grace.
pub fn isolate(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    cmd.kill_on_drop(true);
    oom::prefer(cmd);
    #[cfg(unix)]
    {
        cmd.process_group(0);
        // SAFETY: runs in the child between fork and exec and only calls
        // `signal`, which is async-signal-safe.
        unsafe {
            cmd.pre_exec(default_signal_dispositions);
        }
    }
    cmd
}

/// Reset every catchable signal to `SIG_DFL` (in a child, before exec).
/// Handlers are reset by exec anyway; this undoes inherited `SIG_IGN`s.
#[cfg(unix)]
fn default_signal_dispositions() -> std::io::Result<()> {
    for signal in 1..32 {
        if signal != libc::SIGKILL && signal != libc::SIGSTOP {
            // SAFETY: async-signal-safe; an invalid number only returns SIG_ERR.
            unsafe { libc::signal(signal, libc::SIG_DFL) };
        }
    }
    Ok(())
}

/// A set of owned process groups that is torn down together.
///
/// Cheap to clone; every clone is the same set. Holding a scope does not keep
/// any process alive and does not own the groups: their [`Group`] guards do.
#[derive(Clone, Default)]
pub struct Scope(Arc<ScopeInner>);

#[derive(Default)]
struct ScopeInner {
    /// pgid → how many guards hold it (a pid can come round again after a
    /// release while an older guard is still unwinding).
    groups: Mutex<BTreeMap<i32, usize>>,
    /// Being torn down: a group adopted now is killed at once.
    closed: AtomicBool,
}

static ROOT: LazyLock<Scope> = LazyLock::new(Scope::default);

impl Scope {
    pub fn new() -> Self {
        Self::default()
    }

    /// The process-wide scope. Every group is in it, whichever other scope
    /// adopted it, so terminating it ends every process bruh owns.
    pub fn root() -> Scope {
        ROOT.clone()
    }

    /// The scope work running in this task belongs to, else the root.
    ///
    /// A task-local, so it is *not* inherited by `tokio::spawn` or a `JoinSet`:
    /// capture it before spawning and carry it across with [`Scope::enter`].
    pub fn current() -> Scope {
        SCOPE
            .try_with(Scope::clone)
            .unwrap_or_else(|_| Scope::root())
    }

    /// Run `fut` with this as its [`Scope::current`].
    pub fn enter<F: Future>(self, fut: F) -> impl Future<Output = F::Output> {
        SCOPE.scope(self, fut)
    }

    fn is_root(&self) -> bool {
        Arc::ptr_eq(&self.0, &ROOT.0)
    }

    pub fn is_closed(&self) -> bool {
        self.0.closed.load(Ordering::Acquire)
    }

    /// Groups currently owned through this scope.
    pub fn groups(&self) -> Vec<i32> {
        self.0.groups.lock().unwrap().keys().copied().collect()
    }

    /// The groups a teardown signals: all of them, except detached ones once
    /// the process is suspending.
    fn teardown_groups(&self) -> Vec<i32> {
        let suspended = detached_suspended();
        self.groups()
            .into_iter()
            .filter(|pgid| !(suspended && is_detached(*pgid)))
            .collect()
    }

    /// Number of process groups currently owned through this scope.
    pub fn group_count(&self) -> usize {
        self.0.groups.lock().unwrap().len()
    }

    fn insert(&self, pgid: i32) {
        *self.0.groups.lock().unwrap().entry(pgid).or_default() += 1;
    }

    fn remove(&self, pgid: i32) {
        let mut groups = self.0.groups.lock().unwrap();
        if let Some(count) = groups.get_mut(&pgid) {
            *count -= 1;
            if *count == 0 {
                groups.remove(&pgid);
            }
        }
    }

    /// Admit nothing new; what is already owned keeps running.
    pub fn close(&self) {
        self.0.closed.store(true, Ordering::Release);
    }

    /// The graceful phase of shutting this scope's owner down: close it,
    /// `SIGTERM` every group it owns, wait up to `grace` for them to go, then
    /// `SIGKILL` what is left. Returns once every group is gone or killed.
    ///
    /// The guards are not consumed; they release or kill as they normally
    /// would when their owners finish or are dropped afterwards.
    pub async fn terminate(&self, grace: Duration) {
        self.terminate_with(TERM, grace).await;
    }

    pub(crate) async fn terminate_with(&self, signal: i32, grace: Duration) {
        self.close();
        terminate_groups(&self.teardown_groups(), signal, grace).await;
    }

    /// `SIGKILL` every group this scope owns, now. For a path that cannot wait.
    pub fn kill(&self) {
        self.close();
        for pgid in self.teardown_groups() {
            signal_group(pgid, KILL);
        }
    }
}

/// Gracefully terminate all process groups owned across `scopes` under one
/// shared `timeout` deadline, reporting live remaining counts whenever they
/// change and escalating immediately to `SIGKILL` when `kill_now` turns `true`.
///
/// Closes every scope atomically before signalling so no new group can outlive
/// teardown. Returns immediately when no groups are alive.
pub async fn terminate_scopes_observed<F>(
    scopes: &[Scope],
    timeout: Duration,
    mut kill_now: tokio::sync::watch::Receiver<bool>,
    mut on_remaining: F,
) where
    F: FnMut(usize, Duration),
{
    let mut unique = std::collections::BTreeSet::new();
    for scope in scopes {
        scope.close();
        for pgid in scope.teardown_groups() {
            unique.insert(pgid);
        }
    }
    let (_stopping, mut alive) = Stopping::signal(unique, TERM);
    if alive.is_empty() {
        return;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_count = alive.len();
    on_remaining(last_count, timeout);
    loop {
        alive.retain(|pgid| group_exists(*pgid));
        if alive.is_empty() {
            on_remaining(0, Duration::ZERO);
            return;
        }
        let now = tokio::time::Instant::now();
        let forced = *kill_now.borrow_and_update();
        if forced || now >= deadline {
            for pgid in alive {
                signal_group(pgid, KILL);
            }
            on_remaining(0, Duration::ZERO);
            return;
        }
        if alive.len() != last_count {
            last_count = alive.len();
            on_remaining(last_count, deadline.saturating_duration_since(now));
        }
        let step = POLL.min(deadline.saturating_duration_since(now));
        tokio::select! {
            biased;
            changed = kill_now.changed() => {
                if changed.is_ok() && *kill_now.borrow_and_update() {
                    for pgid in alive {
                        signal_group(pgid, KILL);
                    }
                    on_remaining(0, Duration::ZERO);
                    return;
                }
            }
            _ = tokio::time::sleep(step) => {}
        }
    }
}

/// Graceful shutdown of every process group bruh owns: see [`Scope::terminate`].
pub async fn shutdown(grace: Duration) {
    Scope::root().terminate(grace).await;
}

/// `SIGKILL` every process group bruh owns, at once. The last resort when a
/// graceful shutdown has run out of time.
pub fn kill_all() {
    Scope::root().kill();
}

#[cfg(unix)]
pub(crate) const KILL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
pub(crate) const KILL: i32 = 9;
#[cfg(unix)]
pub(crate) const INT: i32 = libc::SIGINT;
#[cfg(not(unix))]
pub(crate) const INT: i32 = 2;
#[cfg(unix)]
const TERM: i32 = libc::SIGTERM;
#[cfg(not(unix))]
const TERM: i32 = 15;

/// Signal a whole group. Guarded, because the negative-pid form is a loaded
/// gun: `kill(0, ...)` signals *the caller's own process group* — bruh
/// killing itself — and `kill(-1, ...)` signals every process the user can
/// signal. Neither is a plausible child, so refusing them costs nothing and the
/// failure they prevent is total. Two agent projects shipped this bug.
#[cfg(unix)]
fn signal_group(pgid: i32, signal: i32) -> bool {
    pgid > 1 && unsafe { libc::kill(-pgid, signal) } == 0
}

#[cfg(not(unix))]
fn signal_group(_pgid: i32, _signal: i32) -> bool {
    false
}

/// Whether anything is left in the group, an unreaped zombie included.
pub fn group_exists(pgid: i32) -> bool {
    signal_group(pgid, 0)
}

/// Groups a graceful stop has signalled and is still waiting on.
///
/// Stops overlap: at exit the root scope, the session's tasks and its agents
/// are all terminated at once, and every group is in the root as well as in
/// its own scope. A second `SIGTERM` lands on the handler the first one
/// started: a shell trap's `touch` is killed half-way, a program that reads a
/// second interrupt as "quit now" skips its cleanup. A group listed here is
/// only waited on by the later stop, never signalled again.
static STOPPING: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

/// The groups one graceful stop signalled, listed in [`STOPPING`] until the
/// stop ends, however it ends (a stop's future can be dropped mid-grace).
struct Stopping(Vec<i32>);

impl Stopping {
    /// `signal` to each of `groups` no other stop has signalled; returns
    /// the guard and every group still alive, signalled here or before.
    fn signal(groups: impl IntoIterator<Item = i32>, signal: i32) -> (Stopping, Vec<i32>) {
        let mut listed = STOPPING.lock().unwrap();
        let (mut ours, mut alive) = (Vec::new(), Vec::new());
        for pgid in groups {
            if listed.contains(&pgid) {
                if group_exists(pgid) {
                    alive.push(pgid);
                }
            } else if signal_group(pgid, signal) {
                listed.insert(pgid);
                ours.push(pgid);
                alive.push(pgid);
            }
        }
        (Stopping(ours), alive)
    }
}

impl Drop for Stopping {
    fn drop(&mut self) {
        let mut listed = STOPPING.lock().unwrap();
        for pgid in &self.0 {
            listed.remove(pgid);
        }
    }
}

/// `signal` to each group, a wait of at most `grace` for them to empty, then
/// `SIGKILL` for the rest. Exactly one `signal` is sent: a caller choosing its
/// own (Node's `killSignal`) must not see `SIGTERM` race it, and a group
/// another stop is already ending is waited on, not signalled again.
async fn terminate_groups(groups: &[i32], signal: i32, grace: Duration) {
    let (_stopping, mut alive) = Stopping::signal(groups.iter().copied(), signal);
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        // A leader is a zombie until its owner reaps it, which is why the
        // owners keep running during the grace rather than being dropped.
        alive.retain(|pgid| group_exists(*pgid));
        if alive.is_empty() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            for pgid in alive {
                signal_group(pgid, KILL);
            }
            return;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Ownership of one process group whose leader bruh spawned.
///
/// Dropped while still owned, it kills the group with `SIGKILL`. A dropped
/// future runs nothing after its last await point, so `Drop` is the only way
/// to clean up after a cancelled operation: without it, cancelling a
/// backgrounded build leaks the build.
pub struct Group {
    pgid: Option<i32>,
    scope: Option<Scope>,
    detached: bool,
}

impl Group {
    /// Own the group led by `pid`, in [`Scope::current`]. Call right after
    /// spawning a child [`isolate`]d into its own group.
    pub fn adopt(pid: Option<u32>) -> Group {
        Self::adopt_in(pid, &Scope::current())
    }

    /// Own the group led by `pid`, in `scope`. A closed scope — its owner is
    /// already shutting down — admits nothing: the group is killed at once.
    pub fn adopt_in(pid: Option<u32>, scope: &Scope) -> Group {
        Self::adopt_with(pid, scope, false)
    }

    /// Own the group led by a supervisor with a durable spool (see
    /// [`crate::spool`]), in [`Scope::current`]: owned like any other, but left
    /// running by a suspending teardown ([`suspend_detached`]). A supervisor
    /// with a temporary spool is adopted as an ordinary group ([`Group::adopt`]):
    /// nothing could reattach it.
    pub fn adopt_detached(pid: Option<u32>) -> Group {
        if let Ok(Some(group)) = REATTACHED.try_with(|slot| slot.take()) {
            if group.pgid == pid.and_then(|pid| i32::try_from(pid).ok()) {
                return group;
            }
            // The supervisor exited between replay and reading the spool.
            group.release();
        }
        Self::adopt_with(pid, &Scope::current(), true)
    }

    /// Take ownership synchronously, before publishing a restored handle.
    /// Even if cancelled before its first poll, the watcher owns the group.
    /// The Bash executor takes the guard when it rechecks the spool.
    pub(crate) fn watching<F: Future>(
        scope: &Scope,
        supervisor: Option<u32>,
        work: F,
    ) -> impl Future<Output = F::Output> + use<F> {
        let group = supervisor.map(|pid| Self::adopt_with(Some(pid), scope, true));
        REATTACHED.scope(std::cell::RefCell::new(group), work)
    }

    fn adopt_with(pid: Option<u32>, scope: &Scope, detached: bool) -> Group {
        let pgid = pid
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|p| *p > 1);
        let Some(pgid) = pgid else {
            return Group {
                pgid: None,
                scope: None,
                detached: false,
            };
        };
        let root = Scope::root();
        root.insert(pgid);
        let scope = (!scope.is_root()).then(|| scope.clone());
        if let Some(scope) = &scope {
            scope.insert(pgid);
        }
        // Reported under the same lock `suspend_detached` withdraws them
        // with, so no group is left listed for the reaper by a race.
        {
            let mut listed = DETACHED.lock().unwrap();
            if detached {
                listed.insert(pgid);
            }
            if !(detached && detached_suspended()) {
                reaper::send(b'+', pgid);
            }
        }
        if root.is_closed() || scope.as_ref().is_some_and(Scope::is_closed) {
            signal_group(pgid, KILL);
        }
        Group {
            pgid: Some(pgid),
            scope,
            detached,
        }
    }

    /// The process group id, while owned.
    pub fn pgid(&self) -> Option<i32> {
        self.pgid
    }

    /// Send `signal` to the whole group. False when it is no longer owned or
    /// nothing is left in it.
    pub fn signal(&self, signal: i32) -> bool {
        self.pgid.is_some_and(|pgid| signal_group(pgid, signal))
    }

    /// End the group: `signal` to all of it, wait up to `grace` for every
    /// member to go, then `SIGKILL` what is left. The caller must reap its own
    /// child concurrently (or have dropped it) for the leader to stop counting.
    pub async fn terminate(mut self, signal: i32, grace: Duration) {
        if let Some(pgid) = self.pgid {
            terminate_groups(&[pgid], signal, grace).await;
        }
        self.forget();
    }

    /// The leader exited on its own: stop owning the group without signalling
    /// it. The pid may already belong to something else, and anything the
    /// command deliberately left behind is no longer this operation's.
    pub fn release(mut self) {
        self.forget();
    }

    fn forget(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            Scope::root().remove(pgid);
            if let Some(scope) = self.scope.take() {
                scope.remove(pgid);
            }
            if self.detached {
                DETACHED.lock().unwrap().remove(&pgid);
            }
            reaper::send(b'-', pgid);
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid
            && !(self.detached && detached_suspended())
        {
            // SIGKILL rather than SIGTERM: this runs on a timeout, a
            // cancellation or an unwinding panic, where nothing is left to
            // wait, and a process ignoring TERM would leak.
            signal_group(pgid, KILL);
        }
        self.forget();
    }
}

/// The out-of-process safety net for when bruh itself dies without running
/// anything: `SIGKILL`, the OOM killer, a crash, `panic = "abort"`.
mod reaper {
    use std::sync::Mutex;

    /// POSIX sh, so it needs no entry point in whichever binary embeds core.
    /// It ignores the signals a terminal or a `kill` of bruh's group would
    /// send, keeps the live set as a space-separated list, and acts only on
    /// end-of-file — which only bruh's death (or exit) can cause, because only
    /// bruh holds the write end (close-on-exec; children never inherit it).
    pub(super) const SCRIPT: &str = r#"trap '' HUP INT QUIT TERM PIPE TSTP TTIN TTOU
live=' '
while IFS= read -r line; do
  case $line in
    +*) live="$live${line#+} " ;;
    -*) g=${line#-}
        case $live in *" $g "*) live="${live%%" $g "*} ${live#*" $g "}" ;; esac ;;
  esac
done
set -- $live
[ $# -eq 0 ] && exit 0
for g; do kill -s TERM -- "-$g" 2>/dev/null; done
n=0
while [ $n -lt 20 ]; do
  left=
  for g; do kill -s 0 -- "-$g" 2>/dev/null && left=1; done
  [ -z "$left" ] && exit 0
  sleep 0.1 2>/dev/null || sleep 1
  n=$((n + 1))
done
for g; do kill -s KILL -- "-$g" 2>/dev/null; done
"#;

    struct Reaper {
        child: std::process::Child,
        stdin: std::process::ChildStdin,
    }

    static REAPER: Mutex<Option<Reaper>> = Mutex::new(None);

    #[cfg(unix)]
    fn start() -> Option<Reaper> {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(SCRIPT)
            .arg("bruh-reaper")
            .current_dir("/")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // Out of bruh's group: the terminal's Ctrl-C, Ctrl-Z and hangup,
            // and a `kill` of bruh's group, all miss it.
            .process_group(0)
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        // Never block a `Drop` on a reaper that stopped reading: a dropped
        // line costs crash protection for one group, a blocked drop costs
        // the whole process.
        let fd = stdin.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        Some(Reaper { child, stdin })
    }

    #[cfg(not(unix))]
    fn start() -> Option<Reaper> {
        None
    }

    /// Tell the reaper a group was adopted (`+`) or released (`-`).
    pub(super) fn send(op: u8, pgid: i32) {
        use std::io::Write;
        let line = format!("{}{pgid}\n", op as char);
        let mut reaper = REAPER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = reaper.as_mut() {
            match current.stdin.write_all(line.as_bytes()) {
                Ok(()) => return,
                // Only a reader that is gone is replaced. One that is merely
                // behind keeps its list: replacing it would close its pipe and
                // make it reap groups that are still owned.
                Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => return,
                Err(_) => {}
            }
        }
        // A reaper that died (someone killed it) is replaced on the next
        // adoption; it starts empty, so it only covers groups adopted since.
        if let Some(mut old) = reaper.take() {
            let _ = old.child.try_wait();
        }
        if op == b'+'
            && let Some(mut fresh) = start()
        {
            let _ = fresh.stdin.write_all(line.as_bytes());
            *reaper = Some(fresh);
        }
    }

    /// The reaper's pid, for tests.
    pub(super) fn pid() -> Option<u32> {
        REAPER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|reaper| reaper.child.id())
    }
}

/// The pid of the crash reaper, once a group has been adopted.
#[doc(hidden)]
pub fn reaper_pid() -> Option<u32> {
    reaper::pid()
}

/// Run the test `name` alone in a fresh copy of this test binary that inherited
/// [`SESSION_ENV`] from an enclosing bruh; true in that copy, which then runs
/// the test. A test that a command is not told an inherited journal otherwise
/// passes whenever the test process has none to inherit, as in CI.
#[cfg(test)]
pub(crate) fn with_inherited_session(name: &str) -> bool {
    const HELPER: &str = "BRUH_TEST_INHERITED_SESSION";
    const INHERITED: &str = "/elsewhere/inherited.jsonl";
    if std::env::var_os(HELPER).is_some() {
        assert_eq!(std::env::var(SESSION_ENV).as_deref(), Ok(INHERITED));
        assert_eq!(
            std::env::var(SCRATCH_ENV).as_deref(),
            Ok("/elsewhere/inherited-scratch")
        );
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1"])
        .env(HELPER, "1")
        .env(SESSION_ENV, INHERITED)
        .env(SCRATCH_ENV, "/elsewhere/inherited-scratch")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[cfg(all(test, unix))]
mod tests;
