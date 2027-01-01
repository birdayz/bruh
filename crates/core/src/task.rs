//! Tools the runtime is still finishing.
//!
//! A tool that hands back a future stops being the tool's problem here: the
//! runtime mints the id, holds the handle, and owns polling and cancellation.
//! A tool never keeps a table of its own, which is the point — otherwise every
//! tool that wants to run in the background reimplements this badly.

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use futures_util::FutureExt;
use std::time::Duration;
use tokio::time::Instant;

use crate::event::{Event, EventTx};
use crate::inbox::Inbox;
use crate::tool::{Done, OutputKind};

pub mod output;

/// How many visible tasks keep their output: as many as a frontend lists.
const OUTPUTS_KEPT: usize = 100;

/// How many may be *executing* at once per execution pool (foreground or
/// background), per agent.
///
/// Each agent gives foreground work (`slots`) and background work
/// (`background_slots`) separate pools of this size so long-running background
/// services cannot starve foreground calls, allowing up to `2 * MAX_RUNNING`
/// operations per agent to hold a permit at once. Foreground work handed off
/// to the background after its foreground wait gives its foreground permit
/// back and keeps running in neither pool (it cannot queue, already running,
/// behind the background pool); handed off before it started, it waits for a
/// background permit instead. The same holds for the calls a handed-off or
/// background script awaits. Either way a handed-off server or watcher never
/// holds a foreground slot.
///
/// This is not how many may be accepted. A model that can defer can defer
/// fifty, and fifty compilers at once helps nobody — but refusing the
/// fifty-first, or running it inline, would make `background: true` mean
/// something different depending on how busy the agent happened to be. So the
/// cap queues within each pool rather than rejects: every call is taken, and
/// the ones past the limit start as slots free.
pub const MAX_RUNNING: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Accepted, waiting for a slot.
    Queued,
    Running,
    Finished,
    Failed,
    Cancelled,
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            State::Queued => "queued",
            State::Running => "running",
            State::Finished => "finished",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
        };
        f.write_str(s)
    }
}

pub struct Task {
    pub id: u64,
    /// Owner-qualified identity exposed to the model, never a table-local index.
    pub public_id: String,
    pub tool: String,
    /// What the model asked for, verbatim, so `tasks list` can say which build.
    pub args: String,
    pub started: Instant,
    /// Frozen at completion or cancellation, retained after collection.
    pub elapsed: Option<Duration>,
    pub state: State,
    /// Present once it has finished, until collected.
    pub result: Option<Done>,
    /// A visible task's result after it was collected, for a repeated collect.
    collected: Option<Done>,
    /// Whether core already turned this completion into a model-visible message.
    notified: bool,
    /// Foreground operations are owned here but do not become background UI.
    visible: bool,
    /// A session-owned daemon is visible but is not finite one-shot work.
    service: bool,
    observers: usize,
    /// Its completion marker was drained while it was observed: the last
    /// observer to go queues it again (see [`Tasks::take_notification`]).
    marker_owed: bool,
    handle: Option<tokio::task::JoinHandle<TrackedOutput<()>>>,
    /// What it has written so far, for a frontend; dropped for old tasks.
    output: Option<Arc<output::Output>>,
    /// The journal (and call) of the agent whose work admitted it.
    journal: crate::process::Journal,
    /// Open in its journal: it has (or its next batch carries) a
    /// `TaskStarted` fact and no `TaskSettled` yet.
    open_in_journal: bool,
    /// Taken back after a restart that it could not survive.
    lost: bool,
    /// Waited on: a collect of it came back not ready, and nothing has
    /// collected it since. A request the turn serves waits for it
    /// (`docs/specs/agents.md`, "A request waits for the task its turn waits on").
    awaited: bool,
    /// Sent `true` when the task is handed off to the background. Set for
    /// foreground work, whose worker then gives back the foreground permit it
    /// holds (or stops waiting for one), and for a coordinator, whose awaited
    /// calls watch it to do the same.
    handoff: Option<tokio::sync::watch::Sender<bool>>,
}

impl Task {
    fn spool_dirs(&self) -> Vec<String> {
        crate::spool::job_spools(self.journal.call(), self.journal.nested_job())
    }

    /// A one-line summary for `tasks list` and for the view.
    pub fn summary(&self) -> String {
        let age = crate::fmt::tool_duration(self.elapsed.unwrap_or_else(|| self.started.elapsed()));
        format!("{} {} {} — {}", self.public_id, self.state, age, {
            let a: String = self.args.chars().filter(|c| *c != '\n').take(60).collect();
            a
        })
    }

    fn listing(&self) -> Listing {
        Listing {
            id: self.id,
            tool: self.tool.clone(),
            args: self.args.clone(),
            state: self.state,
            elapsed: self.elapsed.unwrap_or_else(|| self.started.elapsed()),
            ready: self.result.is_some(),
        }
    }

    pub(crate) fn entry(&self) -> serde_json::Value {
        let elapsed_ms = u64::try_from(
            self.elapsed
                .unwrap_or_else(|| self.started.elapsed())
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let args = serde_json::from_str::<serde_json::Value>(&self.args)
            .unwrap_or_else(|_| serde_json::Value::String(self.args.clone()));
        let finished = !is_open(self.state);
        let mut entry = serde_json::json!({
            "id": self.public_id,
            "tool": self.tool,
            "state": self.state.to_string(),
            "ready": finished,
            "collected": finished && self.state != State::Cancelled && self.result.is_none(),
            "elapsed_ms": elapsed_ms,
            "args": args,
        });
        if self.state == State::Running
            && let Some(pid) = self
                .output
                .as_ref()
                .and_then(|output| output.shell_leader())
        {
            entry["pid"] = pid.into();
            entry["pgid"] = pid.into();
        }
        entry
    }
}

/// One visible task as a frontend lists it: what was started, and how it is
/// doing now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub id: u64,
    pub tool: String,
    /// What the model asked for, verbatim.
    pub args: String,
    pub state: State,
    /// Since it was accepted: as of the listing while it is open, frozen once
    /// it ended.
    pub elapsed: Duration,
    /// Finished, with a result nobody has collected.
    pub ready: bool,
}

/// A count of what is outstanding, for display.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub running: usize,
    /// Finished, with a result nobody has collected.
    pub ready: usize,
}

/// One finished result the model has not collected or been told about yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Notification {
    pub id: String,
    pub tool: String,
    pub state: State,
    /// It was lost in a restart rather than finished.
    pub lost: bool,
}

/// A snapshot of the task facts to commit with the agent's next batch.
/// The snapshot does not take anything out of the task table.
#[derive(Debug, Default)]
pub(crate) struct Facts {
    pub facts: Vec<crate::durable::Fact>,
    /// Spool directory names ([`crate::spool::collect_dirs`]) that may go
    /// once the facts are journaled: those of settled tasks.
    pub spools: Vec<String>,
    /// Positions in append-only queues; only the owning agent confirms a batch.
    starts: Vec<usize>,
    followups: Vec<usize>,
    retry_spools: usize,
    gates: Vec<(String, crate::process::ResultGate)>,
}

fn tally(inner: &Inner) -> Tally {
    Tally {
        running: inner
            .tasks
            .values()
            .filter(|t| t.visible && is_open(t.state))
            .count(),
        ready: inner
            .tasks
            .values()
            .filter(|t| t.visible && t.result.is_some())
            .count(),
    }
}

fn listing(inner: &Inner) -> Vec<Listing> {
    inner
        .tasks
        .values()
        .filter(|t| t.visible)
        .map(Task::listing)
        .collect()
}

/// Drop the output of ended visible tasks past the newest [`OUTPUTS_KEPT`].
fn forget_old_outputs(inner: &mut Inner) {
    for task in inner
        .tasks
        .values_mut()
        .rev()
        .filter(|t| t.visible)
        .skip(OUTPUTS_KEPT)
    {
        if !is_open(task.state) {
            task.output = None;
        }
    }
}

impl Tally {
    pub fn is_empty(&self) -> bool {
        self.running == 0 && self.ready == 0
    }
}

struct Inner {
    next: u64,
    tasks: BTreeMap<u64, Task>,
    closed: bool,
    inbox: Inbox,
    tx: Arc<Mutex<Option<EventTx>>>,
    changes: tokio::sync::watch::Sender<()>,
    scope: crate::process::Scope,
    /// `TaskNotified` and `TaskSettled` facts not yet committed to the
    /// journal, oldest first ([`Tasks::prepare_facts`]).
    held: Vec<Held>,
    /// Spools of settled tasks whose removal failed, offered again with the
    /// next batch.
    spools: Vec<String>,
    /// `TaskStarted` facts waiting for the batch that commits the result of
    /// the agent's call holding their receipt (none: any batch).
    started: Vec<(Option<crate::process::ResultGate>, crate::durable::StartedTask)>,
    /// Result gates of calls still being answered. After the batch holding a
    /// result, only the operation and its queued facts can still own its gate.
    pending_results: std::collections::HashMap<String, crate::process::ResultGate>,
    /// Handles issued before a restart, of tasks taken back: handle → id.
    aliases: std::collections::HashMap<String, u64>,
    /// Every handle this session's journal recorded, kept or not.
    issued: std::collections::BTreeSet<String>,
    /// The requests the owning agent owes answers to, by number, which its
    /// receipts and not-ready collects name: ending its turn answers them.
    requests: Vec<u64>,
}

impl Inner {
    /// The handle of task `id`: the one it was issued with, else a fresh one.
    fn handle(&self, owner: uuid::Uuid, id: u64) -> String {
        self.tasks
            .get(&id)
            .map_or_else(|| format!("{owner}:{id}"), |task| task.public_id.clone())
    }

    /// Nothing more can be asked of this task: record it, once. `by` is the
    /// work that settled it (collected or cancelled it); its call's result
    /// is what justifies the fact, so the fact, and the spool's removal, wait
    /// for that result. Without one (a teardown, a reported loss) it waits
    /// for nothing but the task's `TaskStarted`.
    fn settle(&mut self, id: u64, by: &crate::process::Journal) {
        let Some(task) = self.tasks.get_mut(&id) else {
            return;
        };
        if !task.open_in_journal {
            return;
        }
        task.open_in_journal = false;
        let handle = task.public_id.clone();
        // Only a call of the journal that records this task is committed by
        // it: another's would never be seen here.
        let gate = by
            .result_gate()
            .filter(|_| by.path().is_some() && by.path() == task.journal.path())
            .cloned();
        let spools = task.spool_dirs();
        self.held.push(Held {
            task: handle.clone(),
            gate,
            fact: crate::durable::Fact::TaskSettled { ids: vec![handle] },
            spools,
        });
    }
}

/// A command waiting for its start fact. Only a weak link to the task table
/// goes into the inbox, which the table itself owns.
pub(crate) struct NestedStart {
    id: u64,
    table: std::sync::Weak<Mutex<Inner>>,
    pub(crate) fact: crate::durable::StartedTask,
}

impl NestedStart {
    pub(crate) fn pending(&self) -> bool {
        self.table.upgrade().is_some_and(|table| {
            let g = table.lock().unwrap();
            g.tasks
                .get(&self.id)
                .is_some_and(|task| is_open(task.state))
        })
    }

    /// Mark the start only from the journal's post-append hook. If the script
    /// was cancelled during the append, queue settlement of the unused key.
    pub(crate) fn confirm(&self) {
        let Some(table) = self.table.upgrade() else {
            return;
        };
        let mut g = table.lock().unwrap();
        if let Some(task) = g.tasks.get_mut(&self.id).filter(|task| is_open(task.state)) {
            task.open_in_journal = true;
        } else {
            g.held.push(Held {
                task: self.fact.id.clone(),
                gate: None,
                fact: crate::durable::Fact::TaskSettled {
                    ids: vec![self.fact.id.clone()],
                },
                spools: self.fact.spool_dirs(),
            });
        }
    }
}

/// A task's `TaskNotified` or `TaskSettled`, waiting for its batch.
struct Held {
    /// The task's handle.
    task: String,
    /// The agent's call whose result must be committed first (none: any).
    gate: Option<crate::process::ResultGate>,
    fact: crate::durable::Fact,
    /// Spools that may go once the fact is journaled.
    spools: Vec<String>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.scope.close();
        for task in self.tasks.values_mut() {
            if let Some(handle) = task.handle.take() {
                handle.abort();
            }
        }
    }
}

/// Non-owning view of an operation table's activity and teardown state.
/// Frontends and agent tables may inspect work, close admission, and await
/// worker cleanup without retaining the table past shutdown.
#[derive(Clone)]
pub struct Activity {
    inner: std::sync::Weak<Mutex<Inner>>,
    workers: tokio::sync::watch::Receiver<usize>,
}

impl Activity {
    /// Whether the owning table or any of its worker futures still exists:
    /// false once its agent has been dropped and with it every operation it
    /// owned.
    pub fn alive(&self) -> bool {
        self.inner.strong_count() > 0 || *self.workers.borrow() > 0
    }

    /// Close the owner without retaining it while cancellation finishes.
    pub fn close(&self) {
        if let Some(inner) = self.inner.upgrade() {
            close_inner(&inner);
        }
    }

    /// Wait until every tracked worker has finished dropping its future.
    pub async fn settled(&self) {
        let mut workers = self.workers.clone();
        while *workers.borrow_and_update() != 0 {
            if workers.changed().await.is_err() {
                break;
            }
        }
    }

    /// [`Tasks::tally`], or nothing once the table is gone.
    pub fn tally(&self) -> Tally {
        self.inner
            .upgrade()
            .map(|inner| tally(&inner.lock().unwrap()))
            .unwrap_or_default()
    }

    /// [`Tasks::listing`], or nothing once the table is gone.
    pub fn listing(&self) -> Vec<Listing> {
        self.inner
            .upgrade()
            .map(|inner| listing(&inner.lock().unwrap()))
            .unwrap_or_default()
    }

    /// A visible task's output so far ([`output`]), or `None` when there is
    /// no such task, it is no longer kept, or the table is gone.
    pub fn output(&self, id: u64) -> Option<Arc<output::Output>> {
        let inner = self.inner.upgrade()?;
        let g = inner.lock().unwrap();
        let task = g.tasks.get(&id).filter(|task| task.visible)?;
        task.output.clone()
    }

    /// [`Tasks::elapsed`], or `None` once the table is gone.
    pub fn elapsed(&self, id: u64) -> Option<std::time::Duration> {
        self.inner
            .upgrade()?
            .lock()
            .unwrap()
            .tasks
            .get(&id)?
            .elapsed
    }

    /// Name the requests the owning agent owes answers to, so its receipts and
    /// not-ready collects can say that ending its turn answers them. Empty for
    /// an agent that answers nobody (the root): the ordinary wording.
    pub fn set_requests(&self, requests: Vec<u64>) {
        if let Some(inner) = self.inner.upgrade() {
            inner.lock().unwrap().requests = requests;
        }
    }

    /// Forget which tasks were waited on: a turn that starts with no request
    /// held for a task does not inherit an earlier turn's waits.
    pub fn forget_waits(&self) {
        if let Some(inner) = self.inner.upgrade() {
            for task in inner.lock().unwrap().tasks.values_mut() {
                task.awaited = false;
            }
        }
    }

    /// The `future_id` of a task that is waited on (a collect of it came back
    /// not ready, and nothing collected it since) and still outstanding: open,
    /// or finished with its completion notice not yet delivered, which will
    /// start another turn. The oldest such task; none once the table is gone.
    pub fn waited_on(&self) -> Option<String> {
        let inner = self.inner.upgrade()?;
        let g = inner.lock().unwrap();
        g.tasks
            .values()
            .find(|task| task.awaited && Tasks::outstanding(task))
            .map(|task| task.public_id.clone())
    }

    /// Executing/queued work or a result which has not been collected. Hidden
    /// foreground operations count too; task visibility is not ownership.
    pub fn has_work(&self) -> bool {
        self.inner.upgrade().is_some_and(|inner| {
            inner
                .lock()
                .unwrap()
                .tasks
                .values()
                .any(|task| is_open(task.state) || task.result.is_some())
        })
    }
}

/// Close admission and cancel all owned operations under the same lock.
fn close_inner(inner: &Mutex<Inner>) {
    let (scope, tx, changes, inbox, cancelled) = {
        let mut g = inner.lock().unwrap();
        g.closed = true;
        let mut cancelled = Vec::new();
        for task in g.tasks.values_mut() {
            if let Some(handle) = task.handle.take() {
                handle.abort();
            }
            if is_open(task.state) {
                task.elapsed = Some(task.started.elapsed());
                task.state = State::Cancelled;
                if task.visible {
                    cancelled.push((task.id, task.tool.clone()));
                }
            }
        }
        (
            g.scope.clone(),
            g.tx.clone(),
            g.changes.clone(),
            g.inbox.clone(),
            cancelled,
        )
    };
    scope.close();
    for (id, tool) in cancelled {
        Tasks::announce(&tx, id, &tool, State::Cancelled, None);
    }
    changes.send_replace(());
    inbox.wake_observers();
}

struct WorkerGuard(Arc<tokio::sync::watch::Sender<usize>>);

impl WorkerGuard {
    fn new(workers: &Arc<tokio::sync::watch::Sender<usize>>) -> Self {
        workers.send_modify(|n| *n += 1);
        Self(workers.clone())
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// Drop the future and all its captures before publishing worker completion.
/// Field order also enforces that ordering when Tokio cancels the worker.
pub(crate) struct Tracked<F> {
    future: Option<std::pin::Pin<Box<F>>>,
    guard: Option<WorkerGuard>,
}

/// A completed output may itself retain resources until its join is consumed.
/// Drop the value before publishing completion, including an abandoned output.
pub(crate) struct TrackedOutput<T> {
    pub(crate) value: T,
    _guard: WorkerGuard,
}

impl<F: std::future::Future> std::future::Future for Tracked<F> {
    type Output = TrackedOutput<F::Output>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        struct ClearOnDrop<'a, F>(&'a mut Option<std::pin::Pin<Box<F>>>);
        impl<F> Drop for ClearOnDrop<'_, F> {
            fn drop(&mut self) {
                *self.0 = None;
            }
        }
        let poll = {
            let clear = ClearOnDrop(&mut this.future);
            let poll = clear
                .0
                .as_mut()
                .expect("worker polled after completion")
                .as_mut()
                .poll(cx);
            if poll.is_pending() {
                std::mem::forget(clear);
            }
            poll
        };
        match poll {
            std::task::Poll::Ready(value) => std::task::Poll::Ready(TrackedOutput {
                value,
                _guard: this.guard.take().expect("worker guard taken once"),
            }),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

/// An active foreground observer suppresses its own redundant completion marker.
/// Dropping observation does not cancel the operation.
pub(crate) struct Observation {
    tasks: Tasks,
    id: Option<u64>,
}

impl Drop for Observation {
    fn drop(&mut self) {
        let requeue = {
            let mut inner = self.tasks.inner.lock().unwrap();
            self.id.filter(|id| {
                inner.tasks.get_mut(id).is_some_and(|task| {
                    task.observers -= 1;
                    let owed = task.marker_owed && Tasks::eligible(task);
                    if task.observers == 0 {
                        task.marker_owed = false;
                    }
                    owed
                })
            })
        };
        if let Some(id) = requeue {
            self.tasks.inbox.push_task_finished(id);
        }
        self.tasks.changed();
    }
}

/// Where a task comes from, beyond the work itself.
#[derive(Default)]
struct Origin {
    /// The journal its work belongs to; else the current one.
    journal: Option<crate::process::Journal>,
    /// The handle it was issued before a restart; else a fresh one.
    handle: Option<String>,
    /// Its completion notice was delivered before a restart.
    notified: bool,
    /// A coordinator's handoffs stay provisional until the worker accepts its result.
    ending: Option<crate::execution::Ending>,
    #[cfg(test)]
    before_foreground_acquire: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    waiting_for_background: Option<tokio::sync::oneshot::Sender<()>>,
}

/// `request #7`, or `requests #7, #8`.
pub fn requests_named(ids: &[u64]) -> String {
    let list: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
    let noun = if ids.len() == 1 { "request" } else { "requests" };
    format!("{noun} {}", list.join(", "))
}

// Both a fresh bash admission and a restored task carry the original arguments.
fn is_service(tool: &str, args: &str) -> bool {
    tool == "bash"
        && serde_json::from_str::<serde_json::Value>(args).is_ok_and(|args| {
            args["service"].as_bool() == Some(true) && args["background"].as_bool() == Some(true)
        })
}

/// Outstanding work, whether or not it has started.
fn is_open(s: State) -> bool {
    matches!(s, State::Queued | State::Running)
}

/// The owned operations for one agent, including its foreground work.
///
/// Cloneable because the spawned future needs to write its result back, and
/// because `Drop` on the last handle is what stops everything.
/// Which execution pool an operation waits in before it starts.
enum Pool {
    /// A coordinator: it holds no execution permit. Its handoff to the
    /// background is signalled to the calls it awaits.
    Coordinator(tokio::sync::watch::Sender<bool>),
    /// Replaying a supervisor starts no new execution.
    Watcher,
    /// Foreground work. A handoff to the background gives its permit back.
    Foreground,
    /// Foreground work a coordinator awaits: it gives its permit back when
    /// its coordinator is handed off (or waits for a background one, if the
    /// coordinator already was).
    Awaited(tokio::sync::watch::Receiver<bool>),
    Background,
}

#[derive(Clone)]
pub struct Tasks {
    inner: Arc<Mutex<Inner>>,
    /// A runtime incarnation, shared by table clones but never copied on replay.
    owner: uuid::Uuid,
    /// The same input path used by human messages. Completion enqueues only an
    /// id; the agent claims and formats it at a safe delivery boundary.
    inbox: Inbox,
    /// Where state changes go. A background task is the one thing that moves
    /// without a turn driving it, so without this a frontend has no way to
    /// learn that anything happened.
    tx: Arc<Mutex<Option<EventTx>>>,
    /// One permit per foreground execution slot. Foreground calls (direct or
    /// nested) contend here rather than behind long-running background tasks.
    slots: Arc<tokio::sync::Semaphore>,
    /// One permit per background execution slot. Background tasks share this
    /// pool so long-running services cannot starve foreground tool calls.
    background_slots: Arc<tokio::sync::Semaphore>,
    /// Versioned notifications, so subscribing before inspecting cannot miss a
    /// completion, cancellation, collection or change in observation.
    changes: tokio::sync::watch::Sender<()>,
    /// The process groups this table's work started. Its operations run with
    /// it as their task-local scope, so a graceful shutdown reaches them.
    scope: crate::process::Scope,
    /// Live futures, including cancelled work whose handle was already removed.
    workers: Arc<tokio::sync::watch::Sender<usize>>,
}

impl Default for Tasks {
    fn default() -> Self {
        Self::with_inbox(Inbox::new())
    }
}

impl Tasks {
    pub fn new() -> Self {
        Self::default()
    }

    /// The model-visible handle for a table-local operation. A fresh table has
    /// a fresh UUID even after process restart or replay of another table's log;
    /// a task taken back after a restart keeps the handle it was issued with.
    pub fn public_id(&self, id: u64) -> String {
        self.inner.lock().unwrap().handle(self.owner, id)
    }

    /// Resolve only this live table's handles, and those of tasks it took back
    /// from its journal after a restart. Historic bare numeric receipts have no
    /// provable owner and must never alias new work with the same index.
    pub fn parse_public_id(&self, handle: &str) -> Result<u64, String> {
        let Some((owner, local)) = handle.split_once(':') else {
            return Err("task id must be an owner-qualified future_id string; legacy numeric IDs cannot identify their owner".into());
        };
        let owner =
            uuid::Uuid::parse_str(owner).map_err(|_| "invalid task future_id owner".to_string())?;
        if owner != self.owner {
            let g = self.inner.lock().unwrap();
            if let Some(id) = g.aliases.get(handle) {
                return Ok(*id);
            }
            if g.issued.contains(handle) {
                return Err(format!(
                    "task future_id {handle} predates a restart of this session, and that task was \
                     not kept: its result was collected, it was cancelled, or its loss was reported"
                ));
            }
            return Err(format!(
                "task future_id {handle} belongs to a different or expired task owner: another \
                 session, a fork, or a run of bruh before a restart that did not record its tasks"
            ));
        }
        let id = local
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0 && id.to_string() == local)
            .ok_or_else(|| "invalid task future_id local ID".to_string())?;
        Ok(id)
    }

    pub(crate) fn with_inbox(inbox: Inbox) -> Self {
        let tx = Arc::new(Mutex::new(None));
        let changes = tokio::sync::watch::channel(()).0;
        let scope = crate::process::Scope::new();
        Tasks {
            inner: Arc::new(Mutex::new(Inner {
                next: 0,
                tasks: BTreeMap::new(),
                closed: false,
                inbox: inbox.clone(),
                tx: tx.clone(),
                changes: changes.clone(),
                scope: scope.clone(),
                held: Vec::new(),
                spools: Vec::new(),
                pending_results: Default::default(),
                started: Vec::new(),
                aliases: Default::default(),
                issued: Default::default(),
                requests: Vec::new(),
            })),
            owner: uuid::Uuid::new_v4(),
            inbox,
            tx,
            slots: Arc::new(tokio::sync::Semaphore::new(MAX_RUNNING)),
            background_slots: Arc::new(tokio::sync::Semaphore::new(MAX_RUNNING)),
            changes,
            scope,
            workers: Arc::new(tokio::sync::watch::channel(0).0),
        }
    }

    /// Send state changes here for as long as the channel lives.
    ///
    /// Set once per session rather than per turn: a task outlives the turn that
    /// started it, and its result is most likely to land when nothing is
    /// running.
    pub fn report_to(&self, tx: EventTx) {
        *self.tx.lock().unwrap() = Some(tx);
    }

    fn announce(
        tx: &Mutex<Option<EventTx>>,
        id: u64,
        tool: &str,
        state: State,
        out: Option<&Done>,
    ) {
        let Some(tx) = tx.lock().unwrap().clone() else {
            return;
        };
        let _ = tx.send(Event::Task {
            id,
            tool: tool.to_string(),
            state,
            result: out.cloned().map(Box::new),
        });
    }

    pub fn activity(&self) -> Activity {
        Activity {
            inner: Arc::downgrade(&self.inner),
            workers: self.workers.subscribe(),
        }
    }

    /// What a status line needs: what is happening, and what is waiting to be
    /// picked up.
    ///
    /// `ready` is the actionable half — a finished task nobody collected is a
    /// result going to waste, and the model cannot see a status bar.
    pub fn tally(&self) -> Tally {
        tally(&self.inner.lock().unwrap())
    }

    /// Accepted and not yet finished, queued or running.
    pub fn running(&self) -> usize {
        let g = self.inner.lock().unwrap();
        g.tasks
            .values()
            .filter(|t| t.visible && is_open(t.state))
            .count()
    }

    /// Finite background work the model may still hear back from: still open,
    /// or finished with a completion notice not yet delivered. A one-shot run
    /// waits while this is nonzero; counting undelivered notices too closes
    /// the gap between a task ending and its notice reaching the inbox.
    pub fn awaited(&self) -> usize {
        let g = self.inner.lock().unwrap();
        g.tasks
            .values()
            .filter(|t| t.visible && !t.service && (is_open(t.state) || Self::eligible(t)))
            .count()
    }

    /// Take ownership of a tool's unfinished work and return its id.
    pub fn spawn(
        &self,
        tool: impl Into<String>,
        args: impl Into<String>,
        fut: impl std::future::Future<Output = Done> + Send + 'static,
    ) -> u64 {
        self.spawn_with(tool, args, fut, Instant::now())
    }

    /// Own background work, retaining its original acceptance time.
    pub(crate) fn spawn_with(
        &self,
        tool: impl Into<String>,
        args: impl Into<String>,
        fut: impl std::future::Future<Output = Done> + Send + 'static,
        started: Instant,
    ) -> u64 {
        self.spawn_owned(
            tool.into(),
            args.into(),
            fut,
            started,
            true,
            Pool::Background,
            Origin::default(),
        )
    }

    /// [`Self::spawn_with`] for work admitted on a task that does not carry its
    /// agent's journal (a script's host call): `journal` is the one it belongs to.
    pub(crate) fn spawn_in(
        &self,
        journal: crate::process::Journal,
        tool: impl Into<String>,
        args: impl Into<String>,
        fut: impl std::future::Future<Output = Done> + Send + 'static,
        started: Instant,
    ) -> u64 {
        self.spawn_owned(
            tool.into(),
            args.into(),
            fut,
            started,
            true,
            Pool::Background,
            Origin {
                journal: Some(journal),
                ..Origin::default()
            },
        )
    }

    /// Reserve an unpublished nested operation. Its work waits for the
    /// agent's acknowledgement before starting; no handle is exposed yet.
    pub(crate) fn reserve_nested(
        &self,
        journal: crate::process::Journal,
        tool: &str,
        args: &str,
        fut: impl std::future::Future<Output = Done> + Send + 'static,
        started: Instant,
        handoff: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> u64 {
        self.spawn_owned(
            tool.to_owned(),
            args.to_owned(),
            fut,
            started,
            false,
            handoff.map_or(Pool::Background, Pool::Awaited),
            Origin {
                journal: Some(journal),
                ..Origin::default()
            },
        )
    }

    pub(crate) fn nested_start(&self, id: u64) -> Option<NestedStart> {
        let g = self.inner.lock().unwrap();
        let task = g.tasks.get(&id).filter(|task| is_open(task.state))?;
        Some(NestedStart {
            id,
            table: Arc::downgrade(&self.inner),
            fact: crate::durable::StartedTask {
                id: task.public_id.clone(),
                tool: task.tool.clone(),
                args: task.args.clone(),
                call: None,
                nested_job: Some(task.journal.nested_job()?.to_owned()),
                journal: task.journal.path()?.to_string_lossy().into_owned(),
            },
        })
    }

    /// Take back a task its journal recorded before a restart, running `fut`
    /// (its call again, which reattaches) under the handle it was issued with.
    pub(crate) fn reattach(
        &self,
        open: &crate::durable::OpenTask,
        journal: crate::process::Journal,
        fut: impl std::future::Future<Output = Done> + Send + 'static,
    ) -> u64 {
        self.spawn_owned(
            open.task.tool.clone(),
            open.task.args.clone(),
            fut,
            Instant::now(),
            true,
            Pool::Watcher,
            Origin {
                journal: Some(journal),
                handle: Some(open.task.id.clone()),
                notified: open.notified,
                ..Origin::default()
            },
        )
    }

    /// Take back a task its journal recorded before a restart that it could
    /// not survive: it is failed and lost, and its completion notice says so.
    /// One whose completion notice was delivered before had finished: its
    /// result is gone, but it is not announced again as stopped.
    pub(crate) fn restore_lost(
        &self,
        open: &crate::durable::OpenTask,
        journal: crate::process::Journal,
    ) -> u64 {
        let output = output::Output::new();
        output.end();
        let id = {
            let mut g = self.inner.lock().unwrap();
            g.next += 1;
            let id = g.next;
            let done = Done::err(if open.notified {
                crate::durable::TASK_NOT_KEPT.to_owned()
            } else {
                format!("(this task {})", crate::durable::TASK_LOST)
            });
            g.tasks.insert(
                id,
                Task {
                    id,
                    public_id: open.task.id.clone(),
                    tool: open.task.tool.clone(),
                    args: open.task.args.clone(),
                    started: Instant::now(),
                    elapsed: Some(Duration::ZERO),
                    state: State::Failed,
                    result: Some(done.clone()),
                    collected: None,
                    notified: open.notified,
                    visible: true,
                    service: is_service(&open.task.tool, &open.task.args),
                    observers: 0,
                    marker_owed: false,
                    handle: None,
                    output: Some(output),
                    journal,
                    open_in_journal: true,
                    lost: !open.notified,
                    awaited: false,
                    handoff: None,
                },
            );
            g.aliases.insert(open.task.id.clone(), id);
            forget_old_outputs(&mut g);
            Self::announce(&self.tx, id, &open.task.tool, State::Failed, Some(&done));
            id
        };
        if !open.notified {
            self.inbox.push_task_finished(id);
        }
        self.changed();
        id
    }

    /// Whether some task is open in its journal (recorded, not settled) with
    /// its completion notice still owed to the model. Once the notice is
    /// delivered only the model can still collect it; no executor is needed.
    pub(crate) fn notice_owed(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .tasks
            .values()
            .any(|task| task.open_in_journal && !task.notified)
    }

    /// Whether this call's own spool is still needed by its background task.
    /// Keep it while the task is open and while its settlement awaits a
    /// journal commit, even if it is already settled in memory.
    pub(crate) fn holds_spool(&self, call: &str) -> bool {
        let g = self.inner.lock().unwrap();
        if g.tasks
            .values()
            .any(|task| task.open_in_journal && task.journal.call() == Some(call))
        {
            return true;
        }
        let dir = crate::spool::dir_name(call);
        g.held.iter().any(|held| held.spools.contains(&dir))
    }

    /// Open a result gate for an invocation. Its background work keeps this
    /// specific gate even if a later invocation reuses the call ID.
    pub(crate) fn begin_result(&self, id: &str) -> crate::process::ResultGate {
        let gate = crate::process::ResultGate::default();
        self.inner
            .lock()
            .unwrap()
            .pending_results
            .insert(id.into(), gate.clone());
        gate
    }

    /// Spools of settled tasks that could not be removed yet (their command
    /// was still being stopped): offered again with the next batch.
    pub(crate) fn retry_spools(&self, dirs: Vec<String>) {
        self.inner.lock().unwrap().spools.extend(dirs);
    }

    /// The handles this session's journal recorded, so one that was not kept
    /// is told apart from one of another session.
    pub(crate) fn restore_issued(&self, handles: impl IntoIterator<Item = String>) {
        self.inner.lock().unwrap().issued.extend(handles);
    }

    /// Facts to commit with the agent's next batch, which commits the results
    /// of the calls `results`, and the spools that may go once they are
    /// journaled (`docs/specs/lifecycle.md`, "Background tasks across a
    /// restart"; release rules from `Bruh.Lifecycle.TaskFacts.applyFixed`):
    ///
    /// - supervised nested commands already committed `TaskStarted` before
    ///   launch. Otherwise it goes with the result of its owning invocation,
    ///   or with the next batch if that invocation was already answered (a
    ///   script starting work after its own background receipt);
    /// - a task's other facts go in order, never before its `TaskStarted`;
    /// - a `TaskSettled` goes with or after the result of the call that
    ///   collected or cancelled the task, and so does the removal of its
    ///   spool.
    pub(crate) fn prepare_facts(&self, results: &[&str]) -> Facts {
        let g = self.inner.lock().unwrap();
        let mut batch = Facts {
            spools: g.spools.clone(),
            retry_spools: g.spools.len(),
            gates: results
                .iter()
                .filter_map(|&id| Some((id.to_owned(), g.pending_results.get(id)?.clone())))
                .collect(),
            ..Default::default()
        };
        let ready = |gate: Option<&crate::process::ResultGate>| {
            gate.is_none_or(|gate| {
                gate.ready() || batch.gates.iter().any(|(_, in_batch)| gate == in_batch)
            })
        };
        // A task whose `TaskStarted` still waits, or one of whose facts does,
        // releases nothing after it.
        let mut blocked = std::collections::HashSet::new();
        for (index, (gate, task)) in g.started.iter().enumerate() {
            if ready(gate.as_ref()) {
                batch.starts.push(index);
                batch
                    .facts
                    .push(crate::durable::Fact::TaskStarted(task.clone()));
            } else {
                blocked.insert(&task.id);
            }
        }
        for (index, held) in g.held.iter().enumerate() {
            if !blocked.contains(&held.task) && ready(held.gate.as_ref()) {
                batch.followups.push(index);
                batch.facts.push(held.fact.clone());
                batch.spools.extend(held.spools.iter().cloned());
            } else {
                blocked.insert(&held.task);
            }
        }
        batch
    }

    /// Confirm only what the journal accepted. Producers may have appended
    /// more facts while it was writing; they belong to the next batch.
    pub(crate) fn confirm_facts(&self, batch: &Facts) {
        fn remove_selected<T>(queue: &mut Vec<T>, indices: &[usize]) {
            let mut selected = indices.iter().copied().peekable();
            let mut index = 0;
            queue.retain(|_| {
                let keep = selected.next_if_eq(&index).is_none();
                index += 1;
                keep
            });
        }

        if batch.starts.is_empty()
            && batch.followups.is_empty()
            && batch.retry_spools == 0
            && batch.gates.is_empty()
        {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        remove_selected(&mut g.started, &batch.starts);
        remove_selected(&mut g.held, &batch.followups);
        g.spools.drain(..batch.retry_spools);
        for (id, gate) in &batch.gates {
            if g.pending_results.get(id) == Some(gate) {
                g.pending_results.remove(id);
            }
            gate.release();
        }
    }

    #[cfg(test)]
    pub(crate) fn take_facts(&self, results: &[&str]) -> Facts {
        let batch = self.prepare_facts(results);
        self.confirm_facts(&batch);
        batch
    }

    /// Own foreground work without announcing it as a background task. A later
    /// promotion changes visibility and gives back the foreground permit (a
    /// queued call waits for a background one instead); it never polls work
    /// again or queues work that already runs.
    pub(crate) fn spawn_foreground(
        &self,
        tool: impl Into<String>,
        args: impl Into<String>,
        fut: impl std::future::Future<Output = Done> + Send + 'static,
        started: Instant,
    ) -> u64 {
        self.spawn_owned(
            tool.into(),
            args.into(),
            fut,
            started,
            false,
            Pool::Foreground,
            Origin::default(),
        )
    }

    /// Foreground work a coordinator awaits (a call nested in a script).
    /// `handoff` is for its coordinator in this task table: once the
    /// coordinator is in the background, the call gives its foreground permit
    /// back, or, not started yet, waits for a background permit instead.
    pub(crate) fn spawn_awaited(
        &self,
        tool: impl Into<String>,
        args: impl Into<String>,
        fut: impl std::future::Future<Output = Done> + Send + 'static,
        started: Instant,
        handoff: tokio::sync::watch::Receiver<bool>,
    ) -> u64 {
        self.spawn_owned(
            tool.into(),
            args.into(),
            fut,
            started,
            false,
            Pool::Awaited(handoff),
            Origin::default(),
        )
    }

    /// A coordinator, holding no execution permit. Its promotion sends
    /// `true` on `handoff`, which the calls it awaits watch.
    pub(crate) fn spawn_coordinator(
        &self,
        tool: &str,
        args: &str,
        fut: impl std::future::Future<Output = Done> + Send + 'static,
        started: Instant,
        ending: Option<crate::execution::Ending>,
        handoff: tokio::sync::watch::Sender<bool>,
    ) -> u64 {
        self.spawn_owned(
            tool.into(),
            args.into(),
            fut,
            started,
            false,
            Pool::Coordinator(handoff),
            Origin {
                ending,
                ..Origin::default()
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_owned(
        &self,
        tool: String,
        args: String,
        fut: impl std::future::Future<Output = Done> + Send + 'static,
        started: Instant,
        visible: bool,
        pool: Pool,
        origin: Origin,
    ) -> u64 {
        let service = is_service(&tool, &args);
        // Created here, where the admitting operation is still current, so a
        // nested call's output reaches its parent's too.
        let output = output::Output::for_task(matches!(pool, Pool::Awaited(_)));
        let journal = origin
            .journal
            .unwrap_or_else(crate::process::Journal::current);
        // Foreground work learns of its own handoff, or of its coordinator's,
        // through this, to give its foreground permit back.
        let (handoff, handed_off, slots) = match pool {
            Pool::Foreground => {
                let (tx, rx) = tokio::sync::watch::channel(false);
                (Some(tx), Some(rx), Some(self.slots.clone()))
            }
            Pool::Awaited(rx) => (None, Some(rx), Some(self.slots.clone())),
            Pool::Background => (None, None, Some(self.background_slots.clone())),
            Pool::Coordinator(tx) => (Some(tx), None, None),
            Pool::Watcher => (None, None, None),
        };
        let background_slots = self.background_slots.clone();
        // Reserve the entry before polling, including its foreground ownership.
        let (id, guard) = {
            let mut g = self.inner.lock().unwrap();
            g.next += 1;
            let id = g.next;
            let closed = g.closed;
            let guard = (!closed).then(|| WorkerGuard::new(&self.workers));
            let open_in_journal = origin.handle.is_some();
            let public_id = origin
                .handle
                .clone()
                .unwrap_or_else(|| format!("{}:{id}", self.owner));
            if open_in_journal {
                g.aliases.insert(public_id.clone(), id);
            }
            g.tasks.insert(
                id,
                Task {
                    id,
                    public_id,
                    tool: tool.clone(),
                    args,
                    started,
                    elapsed: closed.then(|| started.elapsed()),
                    state: if closed {
                        State::Cancelled
                    } else {
                        State::Queued
                    },
                    result: None,
                    collected: None,
                    notified: origin.notified,
                    visible,
                    service,
                    observers: 0,
                    marker_owed: false,
                    handle: None,
                    output: Some(output.clone()),
                    journal: journal.clone(),
                    open_in_journal,
                    lost: false,
                    awaited: false,
                    handoff,
                },
            );
            forget_old_outputs(&mut g);
            if visible && !closed {
                Self::announce(&self.tx, id, &tool, State::Queued, None);
            }
            (id, guard)
        };
        let Some(guard) = guard else {
            output.end();
            if visible {
                Self::announce(&self.tx, id, &tool, State::Cancelled, None);
            }
            drop(fut);
            self.changed();
            return id;
        };
        // A worker must not keep its own owner alive: the final Tasks handle's
        // drop aborts outstanding work, including futures which never resolve.
        let inner = Arc::downgrade(&self.inner);
        let tx = self.tx.clone();
        let inbox = self.inbox.clone();
        let changes = self.changes.clone();
        // Processes the operation starts belong to this table, wherever in
        // the operation they are spawned, and are told the journal of the
        // agent whose call admitted it.
        // Admitted by withheld work (a call with secrets in it), it is withheld
        // too, though it runs on a task of its own.
        let withheld = output::withheld();
        let fut = self.scope.clone().enter(journal.enter(fut));
        let fut: crate::tool::Work = if withheld {
            Box::pin(output.scope(output::withhold(fut)))
        } else {
            Box::pin(output.scope(fut))
        };
        // Dropped with the future, whether it finished, was cancelled, or
        // never started: then nothing more is written.
        let ended = output::EndOnDrop(output);
        let public_id = self.public_id(id);
        let ending = origin.ending;
        #[cfg(test)]
        let before_foreground_acquire = origin.before_foreground_acquire;
        #[cfg(test)]
        let mut waiting_for_background = origin.waiting_for_background;
        let future = async move {
            let _ended = ended;
            // Promoted while queued, foreground work stops waiting for a
            // foreground permit and waits for a background one: it has not
            // started, so it is queued work like any background task.
            let mut handed_off = handed_off;
            let mut slot = match (slots, handed_off.as_mut()) {
                (None, _) => None,
                (Some(slots), None) => {
                    Some(slots.acquire_owned().await.expect("task slots stay open"))
                }
                (Some(slots), Some(handoff)) => {
                    let promoted = async { handoff.wait_for(|promoted| *promoted).await.is_ok() };
                    // Handed off already (a call awaited by a background
                    // script), it never takes a foreground permit.
                    let foreground = slots.acquire_owned();
                    #[cfg(test)]
                    let foreground = async move {
                        if let Some(before) = before_foreground_acquire {
                            before();
                        }
                        foreground.await
                    };
                    let permit = tokio::select! {
                        biased;
                        true = promoted => {
                            handed_off = None;
                            background_slots.clone().acquire_owned().await
                        }
                        permit = foreground => permit,
                    };
                    Some(permit.expect("task slots stay open"))
                }
            };
            loop {
                {
                    let Some(inner) = inner.upgrade() else { return };
                    let mut g = inner.lock().unwrap();
                    if g.closed {
                        return;
                    }
                    let Some(t) = g.tasks.get_mut(&id) else {
                        return;
                    };
                    if t.state != State::Queued {
                        return;
                    }
                    // The handoff can arrive between the select's two polls.
                    // Recheck under the same lock that promote uses to signal
                    // handoff, so it is ordered against the start of the work.
                    if handed_off.as_ref().is_none_or(|handoff| !*handoff.borrow()) {
                        t.state = State::Running;
                        if t.visible {
                            Self::announce(&tx, id, &t.tool, State::Running, None);
                        }
                        break;
                    }
                }
                // Still queued at handoff: give back the foreground permit
                // and wait for a background one before marking it running.
                drop(slot.take());
                handed_off = None;
                let background = background_slots.clone().acquire_owned();
                #[cfg(test)]
                let background = {
                    let mut waiting = waiting_for_background.take();
                    async move {
                        tokio::pin!(background);
                        std::future::poll_fn(|cx| {
                            let poll = background.as_mut().poll(cx);
                            if let Some(waiting) = waiting.take() {
                                // Tell the test only after this worker joins the queue.
                                assert!(poll.is_pending());
                                waiting.send(()).unwrap();
                            }
                            poll
                        })
                        .await
                    }
                };
                slot = Some(background.await.expect("task slots stay open"));
            }
            changes.send_replace(());

            let run = AssertUnwindSafe(fut).catch_unwind();
            tokio::pin!(run);
            // Handed off while running, it gives its foreground permit back
            // and keeps running here, polled by the same worker: a server
            // handed off must not hold a foreground slot for as long as it
            // lives. It does not queue for a background permit, being already
            // running.
            let mut outcome = None;
            if let Some(mut handoff) = handed_off {
                let promoted = async { handoff.wait_for(|promoted| *promoted).await.is_ok() };
                tokio::select! {
                    biased;
                    done = &mut run => outcome = Some(done),
                    true = promoted => drop(slot.take()),
                }
            }
            let mut outcome = match outcome {
                Some(outcome) => outcome,
                None => run.await,
            };
            drop(slot);
            let mut ending = ending;
            if !outcome.as_ref().is_ok_and(|done| !done.is_error)
                && let Some(ending) = ending.take()
            {
                let cleanup = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    if outcome.is_ok() {
                        ending.finish(false);
                    } else {
                        drop(ending);
                    }
                }));
                if let Err(panic) = cleanup
                    && outcome.is_ok()
                {
                    outcome = Err(panic);
                }
            }
            let mut done = match outcome {
                Ok(done) => done,
                Err(panic) => {
                    let message = panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or("unknown panic");
                    Done::err(format!("task {public_id} panicked: {message}"))
                }
            };
            let visible = {
                let Some(inner) = inner.upgrade() else { return };
                let mut g = inner.lock().unwrap();
                let Some(t) = g.tasks.get_mut(&id) else {
                    return;
                };
                // Cancellation has already settled this operation.
                if t.state != State::Running {
                    return;
                }
                t.elapsed = Some(t.started.elapsed());
                done.elapsed = t.elapsed;
                t.state = if done.is_error {
                    State::Failed
                } else {
                    State::Finished
                };
                t.result = Some(done.clone());
                t.handle = None;
                if t.visible {
                    Self::announce(&tx, id, &t.tool, t.state, Some(&done));
                }
                let visible = t.visible;
                // Ending is what makes an old task's output droppable.
                forget_old_outputs(&mut g);
                visible
            };
            // Once the worker has stored the result, cancellation can no longer
            // win. Dropping the guard on an earlier return routes provisional
            // replies to the inbox instead, without taking it under Tasks.
            if let Some(ending) = ending {
                // Dropping a plugin's already-settled value must not suppress
                // wakeups or change the accepted result if its destructor panics.
                let _ = std::panic::catch_unwind(AssertUnwindSafe(|| ending.finish(true)));
            }
            changes.send_replace(());
            // Never acquire the inbox lock while holding the Tasks lock: inbox
            // eligibility checks call back into this table in the other order.
            if visible {
                inbox.push_task_finished(id);
            }
        };
        let handle = tokio::spawn(Tracked {
            future: Some(Box::pin(future)),
            guard: Some(guard),
        });

        let mut g = self.inner.lock().unwrap();
        if !g.closed
            && let Some(t) = g.tasks.get_mut(&id)
            && is_open(t.state)
        {
            t.handle = Some(handle);
        } else {
            // Cancellation can win before the handle is installed.
            handle.abort();
        }
        id
    }

    /// Publish only after releasing the task lock. Inbox observers also need
    /// to wake when an existing marker becomes eligible or stale.
    fn changed(&self) {
        self.changes.send_replace(());
        self.inbox.wake_observers();
    }

    /// Subscribe before checking ready results and input eligibility so a
    /// hidden foreground completion cannot be lost between inspection and wait.
    ///
    /// Also how a frontend learns that [`Tasks::tally`] may have changed when
    /// no task transitioned: a result collected, or delivered to the model.
    pub fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.changes.subscribe()
    }

    pub(crate) fn observe(&self, id: u64) -> Observation {
        let id = self.inner.lock().unwrap().tasks.get_mut(&id).map(|task| {
            task.observers += 1;
            id
        });
        Observation {
            tasks: self.clone(),
            id,
        }
    }

    pub fn state(&self, id: u64) -> Option<State> {
        self.inner.lock().unwrap().tasks.get(&id).map(|t| t.state)
    }

    /// Time until completion or cancellation. It does not grow while a result
    /// waits to be collected, and remains available after it has been taken.
    pub fn elapsed(&self, id: u64) -> Option<Duration> {
        self.inner.lock().unwrap().tasks.get(&id)?.elapsed
    }

    /// Take the result, leaving the task listed as collected.
    pub fn take(&self, id: u64) -> Option<Done> {
        let done = {
            let mut g = self.inner.lock().unwrap();
            let task = g.tasks.get_mut(&id)?;
            let done = task.result.take();
            if done.is_some() {
                task.awaited = false;
            }
            if task.visible && done.is_some() {
                task.collected = done.clone();
                g.settle(id, &crate::process::Journal::current());
            }
            done
        };
        if done.is_some() {
            self.changed();
        }
        done
    }

    /// What collecting a task whose result is gone returns: a background
    /// task's collected result again, or why there is none.
    fn collected_again(task: &Task) -> Done {
        if let Some(before) = &task.collected {
            let mut again = before.clone();
            // JSON and raw reads depend on the exact body bytes.
            if again.output_kind == OutputKind::Text && !before.is_error {
                // The direct-call note is presentation, not part of the value
                // returned to a program observing the same result again.
                if again.value.is_none() {
                    again.value = before.code_value(false).ok().map(Box::new);
                }
                again.text = format!(
                    "(task {} was collected before; this is its result again)\n{}",
                    task.public_id, before.text
                );
            }
            return again;
        }
        Self::unavailable(task)
    }

    fn unavailable(task: &Task) -> Done {
        let mut done = if task.state == State::Cancelled {
            Done::err(format!("task {} was cancelled", task.public_id))
        } else {
            Done::err(format!(
                "task {} has already been collected",
                task.public_id
            ))
        };
        done.elapsed = task.elapsed;
        done
    }

    /// Atomically consume a ready outcome, including lookup/cancellation errors,
    /// or report the original operation's observed pending state.
    fn result_or_state(&self, id: u64) -> Result<Done, State> {
        let done = {
            let mut g = self.inner.lock().unwrap();
            let owner = self.owner;
            let Some(task) = g.tasks.get_mut(&id) else {
                return Ok(Done::err(format!("no task {owner}:{id}")));
            };
            if is_open(task.state) {
                return Err(task.state);
            }
            task.awaited = false;
            let visible = task.visible;
            let done = match task.result.take() {
                Some(done) => {
                    if visible {
                        task.collected = Some(done.clone());
                    }
                    g.settle(id, &crate::process::Journal::current());
                    done
                }
                None => Self::collected_again(task),
            };
            if !visible {
                // Inline completion has no public task receipt to look up later.
                // Do not retain every foreground command's arguments forever.
                g.tasks.remove(&id);
            }
            done
        };
        self.changed();
        Ok(done)
    }

    pub(crate) fn collect_now(&self, id: u64) -> Done {
        match self.result_or_state(id) {
            Ok(done) => done,
            Err(state) => {
                // A collect that finds it still running makes it waited on.
                let requests = {
                    let mut g = self.inner.lock().unwrap();
                    if let Some(task) = g.tasks.get_mut(&id) {
                        task.awaited = true;
                    }
                    g.requests.clone()
                };
                let mut value = serde_json::json!({
                    "id": self.public_id(id),
                    "state": state.to_string(),
                    "ready": false,
                });
                if !requests.is_empty() {
                    value["hint"] = format!(
                        "Work continues under this ID. Your answer to {} waits for it: you may end your turn; its completion notice wakes you to collect this same ID and answer.",
                        requests_named(&requests)
                    )
                    .into();
                }
                Done::json(value)
            }
        }
    }

    /// End only observation when the budget expires, then check atomically: a
    /// completion that raced the timer should still be returned if ready.
    pub(crate) async fn collect_for(&self, id: u64, limit: Duration) -> Done {
        match tokio::time::timeout(limit, self.wait_result(id)).await {
            Ok(done) => done,
            Err(_) => self.collect_now(id),
        }
    }

    /// Wait without polling, and consume the final result exactly once. The
    /// subscription precedes inspection so a completion cannot fall between
    /// the check and registration of a wakeup.
    pub(crate) async fn wait_result(&self, id: u64) -> Done {
        let mut changes = self.subscribe_changes();
        loop {
            if let Ok(done) = self.result_or_state(id) {
                return done;
            }
            if changes.changed().await.is_err() {
                return Done::err(format!("task {} owner was dropped", self.public_id(id)));
            }
        }
    }

    fn pending_receipt(task: &Task, requests: &[u64], reason: &str) -> Done {
        let hint = if task.service {
            "Session-owned service. Check readiness separately; inspect job.status() and job.tail(40). Do not wait for exit to verify startup. Cancel with job.cancel(); one-shot shutdown stops it.".to_owned()
        } else if requests.is_empty() {
            "Work is running. Continue independent work, or wait for the result with tasks collect (in script: return await tasks.get(id).result()). No polling is needed.".to_owned()
        } else {
            // Ending a turn answers the requests it serves: say so, or an
            // agent that ends its turn to wait answers with its waiting.
            format!(
                "This is not the result. Your answer to {} is sent when your turn ends: collect this task before answering (a collect that finds it still running keeps the request open until it finishes).",
                requests_named(requests)
            )
        };
        let receipt = serde_json::json!({
            "future_id": task.public_id,
            "status": task.state.to_string(),
            "reason": reason,
            "notification": "You will receive a user message when this task finishes.",
            "hint": hint,
        });
        Done::ok(receipt.to_string()).with_value(receipt)
    }

    /// Make explicitly backgrounded work visible, without a second admission or
    /// execution. Even an already-ready background invocation receives a
    /// receipt, leaving its outcome for a new collection invocation. Foreground
    /// work handed off this way also gives back its foreground permit, or,
    /// still queued, waits for a background permit instead; a coordinator
    /// promoted this way signals the calls it awaits to do the same.
    pub(crate) fn promote(&self, id: u64) -> Done {
        self.promote_with_reason(id, "background")
    }

    pub(crate) fn promote_with_reason(&self, id: u64, reason: &str) -> Done {
        let (done, notify) = {
            let mut g = self.inner.lock().unwrap();
            let requests = g.requests.clone();
            let owner = self.owner;
            let Some(task) = g.tasks.get_mut(&id) else {
                return Done::err(format!("no task {owner}:{id}"));
            };
            if !is_open(task.state) && task.result.is_none() {
                return Self::unavailable(task);
            }
            let notify = !task.visible && task.result.is_some();
            if let Some(handoff) = task.handoff.take() {
                handoff.send_replace(true);
            }
            if !task.visible {
                task.visible = true;
                Self::announce(&self.tx, id, &task.tool, task.state, task.result.as_ref());
            }
            let receipt = Self::pending_receipt(task, &requests, reason);
            // The receipt is about to be a result in the journal: the task
            // goes with it, so a later executor can take it back.
            let mut fact = None;
            if !task.open_in_journal
                && let Some(path) = task.journal.path()
            {
                fact = Some(crate::durable::StartedTask {
                    id: task.public_id.clone(),
                    tool: task.tool.clone(),
                    args: task.args.clone(),
                    call: task.journal.call().map(str::to_owned),
                    nested_job: task.journal.nested_job().map(str::to_owned),
                    journal: path.to_string_lossy().into_owned(),
                });
                task.open_in_journal = true;
            }
            // A receipt held by a call already committed (a background
            // script's, after its own receipt) waits for no call: the next
            // batch takes it.
            let receipt_gate = task
                .journal
                .result_gate()
                .filter(|gate| !gate.ready())
                .cloned();
            g.started.extend(fact.map(|fact| (receipt_gate, fact)));
            forget_old_outputs(&mut g);
            (receipt, notify)
        };
        if notify {
            self.inbox.push_task_finished(id);
        }
        self.changed();
        done
    }

    /// Waited on still: open, or finished with its notice not yet delivered.
    fn outstanding(task: &Task) -> bool {
        task.visible && (is_open(task.state) || (task.result.is_some() && !task.notified))
    }

    /// Mark the task issued as `handle` waited on, as a not-ready collect does:
    /// a restored agent's held request keeps waiting for it.
    pub fn mark_waited_on(&self, handle: &str) {
        let mut g = self.inner.lock().unwrap();
        let id = g.aliases.get(handle).copied().or_else(|| {
            g.tasks
                .values()
                .find(|task| task.public_id == handle)
                .map(|task| task.id)
        });
        if let Some(task) = id.and_then(|id| g.tasks.get_mut(&id)) {
            task.awaited = true;
        }
    }

    fn eligible(task: &Task) -> bool {
        task.visible && task.result.is_some() && !task.notified && task.observers == 0
    }

    #[cfg(test)]
    pub(crate) fn notification_eligible(&self, id: u64) -> bool {
        self.inner
            .lock()
            .unwrap()
            .tasks
            .get(&id)
            .is_some_and(Self::eligible)
    }

    /// Claim one queued completion without consuming its result.
    ///
    /// The inbox preserves ordering, so it names the id to claim rather than
    /// asking this table for every ready task. A result collected before this
    /// boundary is already model-visible and makes the marker stale.
    pub(crate) fn take_notification(&self, id: u64) -> Option<Notification> {
        let mut g = self.inner.lock().unwrap();
        let task = g.tasks.get_mut(&id)?;
        if !Self::eligible(task) {
            // Observed now, but its notice is still owed once nobody is:
            // the marker is queued again then, not lost.
            if task.observers > 0 && task.visible && task.result.is_some() && !task.notified {
                task.marker_owed = true;
            }
            return None;
        }
        task.notified = true;
        let notification = Notification {
            id: task.public_id.clone(),
            tool: task.tool.clone(),
            state: task.state,
            lost: task.lost,
        };
        if task.lost {
            // Reported is all a lost task can be.
            g.settle(id, &crate::process::Journal::default());
        } else if task.open_in_journal {
            g.held.push(Held {
                task: notification.id.clone(),
                gate: None,
                fact: crate::durable::Fact::TaskNotified {
                    ids: vec![notification.id.clone()],
                },
                spools: Vec::new(),
            });
        }
        Some(notification)
    }

    /// The agent is the owner even when an operation captures a pinned catalog
    /// containing a task-control executor. Break that ownership cycle explicitly.
    pub(crate) fn cancel_all(&self) {
        close_inner(&self.inner);
    }

    pub fn cancel(&self, id: u64) -> bool {
        let mut g = self.inner.lock().unwrap();
        let Some(t) = g.tasks.get_mut(&id) else {
            return false;
        };
        if !is_open(t.state) {
            return false;
        }
        // Dropping the future is what runs the tool's own cleanup — for
        // anything holding a process, its `Drop` reaps the group. `abort`
        // returns before that has finished, so the state is set here rather
        // than waited for.
        if let Some(h) = t.handle.take() {
            h.abort();
        }
        t.elapsed = Some(t.started.elapsed());
        t.state = State::Cancelled;
        if t.visible {
            Self::announce(&self.tx, id, &t.tool, State::Cancelled, None);
        }
        let awaited = t.awaited;
        if !(t.journal.nested_job().is_some() && crate::process::detached_suspended()) {
            g.settle(id, &crate::process::Journal::current());
        }
        forget_old_outputs(&mut g);
        drop(g);
        if awaited {
            // Wake the owner to release held work; there is no result notice.
            self.inbox.push_task_finished(id);
        }
        self.changed();
        true
    }

    /// End the invocation's ownership before handoff. No receipt named hidden
    /// work, so retain neither its arguments nor a result the cancelled call
    /// cannot consume. Visible operations keep the normal cancellation record.
    pub(crate) fn cancel_attached(&self, id: u64) {
        self.cancel(id);
        let mut g = self.inner.lock().unwrap();
        if g.tasks.get(&id).is_some_and(|task| !task.visible) {
            // Completion can beat cancellation before the observer takes
            // its result. Do not lose the open job when removing the entry.
            if !crate::process::detached_suspended() {
                g.settle(id, &crate::process::Journal::current());
            }
            g.tasks.remove(&id);
        }
    }

    /// Every task, newest last.
    pub fn list(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap()
            .tasks
            .values()
            .filter(|t| t.visible)
            .map(Task::summary)
            .collect()
    }

    /// Every visible task, newest last, for a frontend's list of them.
    pub fn listing(&self) -> Vec<Listing> {
        listing(&self.inner.lock().unwrap())
    }

    /// Structured snapshots of every visible task, newest last, for code.
    pub fn entries(&self) -> Vec<serde_json::Value> {
        self.inner
            .lock()
            .unwrap()
            .tasks
            .values()
            .filter(|t| t.visible)
            .map(Task::entry)
            .collect()
    }

    pub(crate) fn visible(&self, id: u64) -> bool {
        let g = self.inner.lock().unwrap();
        g.tasks.get(&id).is_some_and(|task| task.visible)
    }

    /// Non-consuming structured snapshot of one task.
    pub fn inspect(&self, id: u64) -> Option<serde_json::Value> {
        self.inner.lock().unwrap().tasks.get(&id).map(Task::entry)
    }

    /// Those still running or holding an uncollected result, for the view.
    pub fn open(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap()
            .tasks
            .values()
            .filter(|t| t.visible && (is_open(t.state) || t.result.is_some()))
            .map(Task::summary)
            .collect()
    }

    /// The process groups this table's operations own.
    pub fn scope(&self) -> &crate::process::Scope {
        &self.scope
    }

    /// Number of process groups currently owned by this table's operations.
    pub fn active_process_count(&self) -> usize {
        self.scope.group_count()
    }

    /// Cancel all operations and await worker drop under `settle_grace`,
    /// assuming the table's process scope was already terminated.
    pub async fn finish_shutdown(&self, settle_grace: std::time::Duration) {
        self.cancel_all();
        let _ = tokio::time::timeout(settle_grace, self.settled()).await;
    }

    /// End every operation, gracefully: `SIGTERM` the process groups they
    /// own while they still run (so each sees its command end and reaps it),
    /// wait up to `grace`, `SIGKILL` the rest, then close admission, abort
    /// what is left, and wait up to `grace` for every worker future to finish
    /// dropping. The table admits no new work or process afterwards.
    /// [`Self::abort_all`] is the immediate form; dropping the last handle is
    /// the safety net.
    pub async fn shutdown(&self, grace: std::time::Duration) {
        self.scope.terminate(grace).await;
        self.cancel_all();
        let _ = tokio::time::timeout(grace, self.settled()).await;
    }

    /// At the end of a one-shot interaction, close admission before sending
    /// Ctrl-C to owned groups. Workers can still reap during the grace period;
    /// no queued operation can start. Other scopes retain normal shutdown.
    pub async fn interrupt_and_shutdown(&self, grace: Duration) {
        self.inner.lock().unwrap().closed = true;
        self.scope.terminate_with(crate::process::INT, grace).await;
        self.finish_shutdown(grace).await;
    }

    /// Wait until every tracked worker has finished dropping its future.
    pub async fn settled(&self) {
        let mut workers = self.workers.subscribe();
        while *workers.borrow_and_update() != 0 {
            if workers.changed().await.is_err() {
                break;
            }
        }
    }

    pub(crate) fn track<F: std::future::Future>(&self, future: F) -> Option<Tracked<F>> {
        let guard = {
            let g = self.inner.lock().unwrap();
            (!g.closed).then(|| WorkerGuard::new(&self.workers))
        };
        let Some(guard) = guard else {
            drop(future);
            return None;
        };
        Some(Tracked {
            future: Some(Box::pin(future)),
            guard: Some(guard),
        })
    }

    /// Stop everything. Called when the agent goes away.
    pub fn abort_all(&self) {
        let mut g = self.inner.lock().unwrap();
        for t in g.tasks.values_mut() {
            if let Some(h) = t.handle.take() {
                h.abort();
            }
            if is_open(t.state) {
                t.elapsed = Some(t.started.elapsed());
                t.state = State::Cancelled;
            }
        }
        drop(g);
        self.changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn a_visible_task_keeps_what_it_wrote_and_says_when_it_ended() {
        use output::{Stream, Writer};
        let tasks = Tasks::new();
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let id = tasks.spawn("bash", "{}", async move {
            Writer::current(Stream::Stdout).write(b"building\n");
            let _ = wait.await;
            Writer::current(Stream::Stderr).write(b"warning\n");
            Done::ok("built")
        });
        state_is(&tasks, id, State::Running).await;
        let output = tasks.activity().output(id).expect("a visible task has output");
        let mut changes = output.subscribe();
        tokio::time::timeout(Duration::from_secs(2), async {
            while output.read(0).end == 0 {
                changes.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let first = output.read(0);
        assert_eq!(first.chunks[0].text, "building\n");
        assert!(!first.ended);
        go.send(()).unwrap();
        state_is(&tasks, id, State::Finished).await;
        let rest = output.read(first.end);
        assert_eq!(rest.chunks.len(), 1);
        assert_eq!(
            (rest.chunks[0].stream, rest.chunks[0].text.as_str()),
            (Stream::Stderr, "warning\n")
        );
        assert!(rest.ended);
        // A hidden foreground operation has none to show.
        let hidden = tasks.spawn_foreground("bash", "{}", async { Done::ok("") }, Instant::now());
        assert!(tasks.activity().output(hidden).is_none());
    }

    #[tokio::test]
    async fn only_the_newest_ended_tasks_keep_their_output_however_they_were_admitted() {
        let tasks = Tasks::new();
        // All admitted at once, while open; they end afterwards.
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let ids: Vec<u64> = (0..OUTPUTS_KEPT + 20)
            .map(|_| {
                let gate = gate.clone();
                tasks.spawn("bash", "{}", async move {
                    let _ = gate.acquire().await;
                    Done::ok("")
                })
            })
            .collect();
        assert!(ids.iter().all(|id| tasks.activity().output(*id).is_some()));
        gate.add_permits(ids.len());
        for id in &ids {
            state_is(&tasks, *id, State::Finished).await;
        }
        let kept = ids
            .iter()
            .filter(|id| tasks.activity().output(**id).is_some())
            .count();
        assert_eq!(kept, OUTPUTS_KEPT);
        assert!(tasks.activity().output(ids[0]).is_none());
        assert!(tasks.activity().output(*ids.last().unwrap()).is_some());
    }

    #[tokio::test]
    async fn work_admitted_while_withheld_writes_nothing_live() {
        use output::{Stream, Writer};
        let tasks = Tasks::new();
        let id = output::withhold(async {
            tasks.spawn("bash", "{}", async {
                Writer::current(Stream::Stdout).write(b"secret");
                Done::ok("")
            })
        })
        .await;
        state_is(&tasks, id, State::Finished).await;
        assert_eq!(tasks.activity().output(id).unwrap().read(0).end, 0);
        // Admitted plainly, the same work streams.
        let id = tasks.spawn("bash", "{}", async {
            Writer::current(Stream::Stdout).write(b"plain");
            Done::ok("")
        });
        state_is(&tasks, id, State::Finished).await;
        assert_eq!(tasks.activity().output(id).unwrap().read(0).end, 5);
    }

    #[tokio::test]
    async fn a_cancelled_task_s_output_ends() {
        let tasks = Tasks::new();
        let id = tasks.spawn("sleep", "{}", std::future::pending());
        let output = tasks.activity().output(id).unwrap();
        assert!(tasks.cancel(id));
        let mut changes = output.subscribe();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !output.read(0).ended {
                changes.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    async fn state_is(tasks: &Tasks, id: u64, state: State) {
        let mut changes = tasks.changes.subscribe();
        tokio::time::timeout(Duration::from_secs(2), async {
            while tasks.state(id) != Some(state) {
                changes.changed().await.unwrap();
            }
        })
        .await
        .expect("task did not reach expected state");
    }

    /// Hold a cancelled future inside Drop, retaining its catalog-like Tasks
    /// capture until the test explicitly releases cancellation cleanup.
    struct HeldWorker {
        _tasks: Tasks,
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    struct ReleaseWorker(Arc<(Mutex<bool>, std::sync::Condvar)>);

    impl ReleaseWorker {
        fn release(&self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }
    }

    impl Drop for ReleaseWorker {
        fn drop(&mut self) {
            self.release();
        }
    }

    impl Drop for HeldWorker {
        fn drop(&mut self) {
            let _ = self.entered.take().unwrap().send(());
            let (released, wake) = &*self.gate;
            let mut released = released.lock().unwrap();
            while !*released {
                released = wake.wait(released).unwrap();
            }
        }
    }

    fn held_worker(
        tasks: &Tasks,
    ) -> (
        HeldWorker,
        ReleaseWorker,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (entered, wait) = tokio::sync::oneshot::channel();
        (
            HeldWorker {
                _tasks: tasks.clone(),
                entered: Some(entered),
                gate: gate.clone(),
            },
            ReleaseWorker(gate),
            wait,
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tracked_workers_drop_resources_before_settling_in_every_exit_path() {
        for exit in ["unpolled cancellation", "completed output", "poll panic"] {
            let tasks = Tasks::new();
            let activity = tasks.activity();
            let (held, release, entered) = held_worker(&tasks);
            let tracked_tasks = tasks.clone();
            let thread = std::thread::spawn(move || {
                // A separate current-thread runtime makes abort-before-first-
                // poll and abort-after-completion deterministic, not races.
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                match exit {
                    "unpolled cancellation" => {
                        let tracked = tracked_tasks
                            .track(async move {
                                let _held = held;
                                std::future::pending::<()>().await;
                            })
                            .unwrap();
                        let handle = runtime.spawn(tracked);
                        handle.abort();
                        assert!(runtime.block_on(handle).err().unwrap().is_cancelled());
                    }
                    "completed output" => {
                        let (completed, wait) = tokio::sync::oneshot::channel();
                        let tracked = tracked_tasks
                            .track(async move {
                                completed.send(()).unwrap();
                                held
                            })
                            .unwrap();
                        let handle = runtime.spawn(tracked);
                        runtime.block_on(wait).unwrap();
                        // This runtime polled the worker to completion before
                        // it could observe the signal sent by that worker.
                        assert!(handle.is_finished());
                        handle.abort();
                        drop(handle);
                    }
                    "poll panic" => {
                        struct Panics {
                            _held: HeldWorker,
                        }
                        impl std::future::Future for Panics {
                            type Output = ();
                            fn poll(
                                self: std::pin::Pin<&mut Self>,
                                _: &mut std::task::Context<'_>,
                            ) -> std::task::Poll<()> {
                                panic!("worker poll panicked");
                            }
                        }
                        let handle =
                            runtime.spawn(tracked_tasks.track(Panics { _held: held }).unwrap());
                        assert!(runtime.block_on(handle).err().unwrap().is_panic());
                    }
                    _ => unreachable!(),
                }
            });
            tokio::time::timeout(Duration::from_secs(2), entered)
                .await
                .unwrap()
                .unwrap();
            assert!(tasks.settled().now_or_never().is_none(), "{exit}");
            release.release();
            thread.join().unwrap();
            tasks.settled().await;
            drop(tasks);
            assert!(!activity.alive(), "{exit}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_waits_for_open_previously_cancelled_and_removed_worker_drops() {
        let tasks = Tasks::new();
        let activity = tasks.activity();
        let mut workers = Vec::new();
        for hidden in [false, false, true] {
            let (held, release, entered) = held_worker(&tasks);
            let future = async move {
                let _held = held;
                std::future::pending::<Done>().await
            };
            let id = if hidden {
                tasks.spawn_foreground("held", "hidden", future, Instant::now())
            } else {
                tasks.spawn("held", "visible", future)
            };
            state_is(&tasks, id, State::Running).await;
            workers.push((id, release, entered));
        }
        // These calls must return before their futures finish dropping, even
        // though they remove the handles shutdown used to rely on.
        assert!(tasks.cancel(workers[1].0));
        tasks.cancel_attached(workers[2].0);
        assert_eq!(tasks.state(workers[1].0), Some(State::Cancelled));
        assert_eq!(tasks.state(workers[2].0), None);
        for (_, _, entered) in &mut workers[1..] {
            tokio::time::timeout(Duration::from_secs(2), entered)
                .await
                .unwrap()
                .unwrap();
        }
        let shutdown = async move {
            tasks.shutdown(crate::process::GRACE).await;
            drop(tasks);
        };
        tokio::pin!(shutdown);
        assert!(shutdown.as_mut().now_or_never().is_none());
        tokio::time::timeout(Duration::from_secs(2), &mut workers[0].2)
            .await
            .unwrap()
            .unwrap();
        assert!(activity.alive());
        assert!(shutdown.as_mut().now_or_never().is_none());
        // Release one at a time: every worker, not only the open entry, counts.
        for (_, release, _) in &workers[..2] {
            release.release();
            assert!(shutdown.as_mut().now_or_never().is_none());
        }
        workers[2].1.release();
        tokio::time::timeout(Duration::from_secs(2), shutdown)
            .await
            .unwrap();
        assert!(!activity.alive());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_bounds_drop_cleanup_and_closed_tables_drop_new_work_inline() {
        let tasks = Tasks::new();
        let activity = tasks.activity();
        let (held, release, entered) = held_worker(&tasks);
        let id = tasks.spawn("held", "cancelled", async move {
            let _held = held;
            std::future::pending::<Done>().await
        });
        state_is(&tasks, id, State::Running).await;
        assert!(tasks.cancel(id));
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .unwrap()
            .unwrap();
        let grace = Duration::from_millis(80);
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(1), tasks.shutdown(grace))
            .await
            .expect("shutdown exceeded its cancellation grace");
        assert!(started.elapsed() >= grace);
        assert!(activity.alive(), "held cancellation was reported settled");
        assert!(tasks.scope().is_closed());

        struct NeverPolled(Arc<std::sync::atomic::AtomicBool>);
        impl std::future::Future for NeverPolled {
            type Output = Done;
            fn poll(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Done> {
                panic!("closed table spawned a worker");
            }
        }
        impl Drop for NeverPolled {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let id = tasks.spawn("late", "closed", NeverPolled(dropped.clone()));
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(tasks.state(id), Some(State::Cancelled));
        assert!(tasks.elapsed(id).is_some());
        assert!(tasks.inner.lock().unwrap().tasks[&id].handle.is_none());
        assert_eq!(*tasks.workers.borrow(), 1, "closed spawn added a worker");
        release.release();
        tokio::time::timeout(Duration::from_secs(2), tasks.settled())
            .await
            .unwrap();
        dropped.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(tasks.track(NeverPolled(dropped.clone())).is_none());
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            *tasks.workers.borrow(),
            0,
            "closed admission added a worker"
        );
        drop(tasks);
        assert!(!activity.alive());
    }

    #[test]
    fn public_handles_bind_one_runtime_owner_not_a_local_counter() {
        let source = Tasks::new();
        let source_handle = source.public_id(1);
        assert_eq!(source.clone().parse_public_id(&source_handle), Ok(1));
        let fork = Tasks::new();
        assert_ne!(source_handle, fork.public_id(1));
        assert!(
            fork.parse_public_id(&source_handle)
                .unwrap_err()
                .contains("different or expired")
        );
        drop(source);
        let restarted = Tasks::new();
        assert!(restarted.parse_public_id(&source_handle).is_err());
        for legacy in ["1", "01", ""] {
            assert!(
                restarted
                    .parse_public_id(legacy)
                    .unwrap_err()
                    .contains("owner-qualified")
            );
        }
        for local in ["0", "01", "+1", "1:2", "18446744073709551616"] {
            let invalid = format!("{}:{local}", restarted.owner);
            assert!(
                restarted.parse_public_id(&invalid).is_err(),
                "accepted {invalid}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn foreground_work_is_owned_but_hidden_even_after_completion() {
        let tasks = Tasks::new();
        let (tx, mut events) = crate::event::channel();
        tasks.report_to(tx);
        let accepted = Instant::now();
        tokio::time::advance(Duration::from_secs(12)).await;
        let (release, wait) = tokio::sync::oneshot::channel();
        let id = tasks.spawn_foreground(
            "bash",
            "build",
            async {
                wait.await.unwrap();
                Done::ok("built")
            },
            accepted,
        );
        state_is(&tasks, id, State::Running).await;
        assert!(tasks.list().is_empty());
        assert!(tasks.open().is_empty());
        assert_eq!(tasks.tally(), Tally::default());
        tokio::time::advance(Duration::from_secs(8)).await;
        release.send(()).unwrap();
        state_is(&tasks, id, State::Finished).await;
        assert!(tasks.list().is_empty());
        assert!(tasks.open().is_empty());
        assert_eq!(tasks.tally(), Tally::default());
        assert!(!tasks.notification_eligible(id));
        assert!(tasks.take_notification(id).is_none());
        assert!(events.try_recv().is_err(), "foreground duplicated ToolEnd");
        let done = tasks.wait_result(id).await;
        assert_eq!(done.text, "built");
        assert_eq!(done.elapsed, Some(Duration::from_secs(20)));
    }

    #[tokio::test]
    async fn activity_tracks_ownership_not_visibility_and_does_not_extend_its_lifetime() {
        let tasks = Tasks::new();
        let activity = tasks.activity();
        assert!(!activity.has_work());
        let id = tasks.spawn_foreground(
            "bash",
            "hidden command",
            async { Done::ok("uncollected") },
            Instant::now(),
        );
        assert!(activity.has_work());
        state_is(&tasks, id, State::Finished).await;
        assert!(activity.has_work());
        tasks.wait_result(id).await;
        assert!(!activity.has_work());
        let id = tasks.spawn("bash", "cancelled", std::future::pending());
        assert!(activity.has_work());
        tasks.cancel(id);
        assert!(!activity.has_work());
        tasks.spawn("bash", "outlives model turn", std::future::pending());
        assert!(activity.has_work());
        drop(tasks);
        assert!(
            !activity.has_work(),
            "activity retained its operation owner"
        );
    }

    #[tokio::test]
    async fn the_listing_shows_visible_tasks_with_their_arguments_and_readiness() {
        let tasks = Tasks::new();
        let activity = tasks.activity();
        tasks.spawn_foreground(
            "bash",
            "{\"command\":\"hidden\"}",
            std::future::pending(),
            Instant::now(),
        );
        let server = tasks.spawn(
            "bash",
            "{\"command\":\"npm run dev\"}",
            std::future::pending(),
        );
        let build = tasks.spawn("bash", "{\"command\":\"make\"}", async {
            Done::ok("built")
        });
        state_is(&tasks, server, State::Running).await;
        state_is(&tasks, build, State::Finished).await;
        let listed = tasks.listing();
        let through_activity = activity.listing();
        assert_eq!(through_activity.len(), 2);
        assert_eq!(through_activity[1], listed[1]);
        let [running, finished] = listed.as_slice() else {
            panic!("hidden work listed: {listed:?}");
        };
        assert_eq!(
            (running.id, running.tool.as_str(), running.args.as_str()),
            (server, "bash", "{\"command\":\"npm run dev\"}")
        );
        assert_eq!((running.state, running.ready), (State::Running, false));
        assert_eq!((finished.state, finished.ready), (State::Finished, true));
        let elapsed = finished.elapsed;
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(
            tasks.listing()[1].elapsed,
            elapsed,
            "an ended task's time grew"
        );
        assert!(tasks.listing()[0].elapsed >= running.elapsed + Duration::from_millis(5));
        tasks.take(build);
        tasks.cancel(server);
        let listed = tasks.listing();
        assert_eq!(
            (listed[0].state, listed[0].ready),
            (State::Cancelled, false)
        );
        assert_eq!((listed[1].state, listed[1].ready), (State::Finished, false));
        drop(tasks);
        assert!(activity.listing().is_empty());
    }

    #[tokio::test]
    async fn status_stays_ready_once_a_task_has_ended() {
        let tasks = Tasks::new();
        let flags = |id| {
            let status = tasks.inspect(id).unwrap();
            (
                status["state"].as_str().unwrap().to_owned(),
                status["ready"].as_bool().unwrap(),
                status["collected"].as_bool().unwrap(),
            )
        };
        let finished = tasks.spawn("bash", "{}", async { Done::ok("built") });
        let failed = tasks.spawn("bash", "{}", async { Done::err("broken") });
        let cancelled = tasks.spawn("bash", "{}", std::future::pending());
        let lost = tasks.restore_lost(
            &crate::durable::OpenTask {
                task: crate::durable::StartedTask {
                    id: format!("{}:9", uuid::Uuid::new_v4()),
                    tool: "bash".into(),
                    args: "{}".into(),
                    call: None,
                    nested_job: None,
                    journal: String::new(),
                },
                notified: false,
            },
            crate::process::Journal::default(),
        );
        state_is(&tasks, finished, State::Finished).await;
        state_is(&tasks, failed, State::Failed).await;
        state_is(&tasks, cancelled, State::Running).await;
        assert_eq!(flags(cancelled), ("running".into(), false, false));
        tasks.cancel(cancelled);
        let mut wrong = Vec::new();
        for (id, state, has_result) in [
            (finished, "finished", true),
            (failed, "failed", true),
            (lost, "failed", true),
            (cancelled, "cancelled", false),
        ] {
            for collected in [false, has_result] {
                let (seen, expected) = (flags(id), (state.to_owned(), true, collected));
                if seen != expected {
                    wrong.push(format!("{seen:?}, not {expected:?}"));
                }
                tasks.wait_result(id).await;
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[tokio::test]
    async fn abandoned_foreground_entries_are_retired_before_or_after_completion() {
        let tasks = Tasks::new();
        let slots = tasks
            .slots
            .clone()
            .acquire_many_owned(MAX_RUNNING as u32)
            .await
            .unwrap();
        let queued = tasks.spawn_foreground(
            "bash",
            "queued command",
            std::future::pending(),
            Instant::now(),
        );
        tasks.cancel_attached(queued);
        assert_eq!(tasks.state(queued), None);
        drop(slots);

        let running = tasks.spawn_foreground(
            "bash",
            "running command",
            std::future::pending(),
            Instant::now(),
        );
        state_is(&tasks, running, State::Running).await;
        tasks.cancel_attached(running);
        assert_eq!(tasks.state(running), None);

        let finished = tasks.spawn_foreground(
            "bash",
            "finished command",
            async { Done::ok("unconsumed result") },
            Instant::now(),
        );
        state_is(&tasks, finished, State::Finished).await;
        tasks.cancel_attached(finished);
        assert_eq!(tasks.state(finished), None);
        assert!(tasks.inner.lock().unwrap().tasks.is_empty());
    }

    #[tokio::test]
    async fn promotion_never_requeues_execution_or_acquires_another_permit() {
        let tasks = Tasks::new();
        let slots = tasks
            .slots
            .clone()
            .acquire_many_owned((MAX_RUNNING - 1) as u32)
            .await
            .unwrap();
        let (release, wait) = tokio::sync::oneshot::channel();
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = executions.clone();
        let id = tasks.spawn_foreground(
            "bash",
            "build",
            async move {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                wait.await.unwrap();
                Done::ok("built")
            },
            Instant::now(),
        );
        state_is(&tasks, id, State::Running).await;
        assert_eq!(tasks.slots.available_permits(), 0);
        for _ in 0..3 {
            let receipt = tasks.promote(id);
            let value: serde_json::Value = serde_json::from_str(&receipt.text).unwrap();
            assert_eq!(value["future_id"], tasks.public_id(id));
            assert_eq!(value["status"], "running");
            assert_eq!(value["reason"], "background");
            assert!(!receipt.is_error);
        }
        assert_eq!(tasks.list().len(), 1);
        release.send(()).unwrap();
        assert_eq!(tasks.wait_result(id).await.text, "built");
        assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(tasks.slots.available_permits(), 1);
        drop(slots);
    }

    /// Issue #101: promotion gives back the foreground permit of running work.
    #[tokio::test]
    async fn handed_off_running_work_gives_back_its_foreground_permit() {
        let tasks = Tasks::new();
        let mut ids = Vec::new();
        for _ in 0..MAX_RUNNING {
            let id = tasks.spawn_foreground(
                "bash",
                "serve",
                futures_util::future::pending::<Done>(),
                Instant::now(),
            );
            state_is(&tasks, id, State::Running).await;
            ids.push(id);
        }
        assert_eq!(tasks.slots.available_permits(), 0);
        for &id in &ids {
            assert!(!tasks.promote(id).is_error);
        }
        let next =
            tasks.spawn_foreground("bash", "next", async { Done::ok("ran") }, Instant::now());
        let done = tokio::time::timeout(Duration::from_secs(2), tasks.wait_result(next))
            .await
            .expect("handed-off work kept its foreground permits");
        assert_eq!(done.text, "ran");
        // Handed-off work counts against neither pool, and still runs.
        assert_eq!(tasks.background_slots.available_permits(), MAX_RUNNING);
        for &id in &ids {
            assert_eq!(tasks.state(id), Some(State::Running));
        }
    }

    /// Issue #129: calls a coordinator awaits give their foreground permits
    /// back when the coordinator is handed off.
    #[tokio::test]
    async fn calls_awaited_by_a_handed_off_coordinator_give_back_their_foreground_permits() {
        let tasks = Tasks::new();
        let (handoff, handed_off) = tokio::sync::watch::channel(false);
        let coordinator = tasks.spawn_coordinator(
            "script",
            "serve",
            futures_util::future::pending::<Done>(),
            Instant::now(),
            None,
            handoff,
        );
        let mut awaited = Vec::new();
        for _ in 0..MAX_RUNNING {
            let id = tasks.spawn_awaited(
                "bash",
                "serve",
                futures_util::future::pending::<Done>(),
                Instant::now(),
                handed_off.clone(),
            );
            state_is(&tasks, id, State::Running).await;
            awaited.push(id);
        }
        assert_eq!(tasks.slots.available_permits(), 0);
        assert!(!tasks.promote(coordinator).is_error);
        let next =
            tasks.spawn_foreground("bash", "next", async { Done::ok("ran") }, Instant::now());
        let done = tokio::time::timeout(Duration::from_secs(2), tasks.wait_result(next))
            .await
            .expect("calls of a handed-off coordinator kept their foreground permits");
        assert_eq!(done.text, "ran");
        for &id in &awaited {
            assert_eq!(tasks.state(id), Some(State::Running));
        }
    }

    /// A call started by a coordinator already in the background never takes
    /// a foreground permit: it waits in the background pool.
    #[tokio::test]
    async fn calls_of_a_background_coordinator_wait_in_the_background_pool() {
        let tasks = Tasks::new();
        let (handoff, handed_off) = tokio::sync::watch::channel(false);
        let coordinator = tasks.spawn_coordinator(
            "script",
            "serve",
            futures_util::future::pending::<Done>(),
            Instant::now(),
            None,
            handoff,
        );
        assert!(!tasks.promote(coordinator).is_error);
        let background = tasks
            .background_slots
            .clone()
            .acquire_many_owned(MAX_RUNNING as u32)
            .await
            .unwrap();
        let id = tasks.spawn_awaited(
            "bash",
            "late",
            async { Done::ok("ran") },
            Instant::now(),
            handed_off,
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(tasks.state(id), Some(State::Queued));
        assert_eq!(tasks.slots.available_permits(), MAX_RUNNING);
        drop(background);
        let done = tokio::time::timeout(Duration::from_secs(2), tasks.wait_result(id))
            .await
            .unwrap();
        assert_eq!(done.text, "ran");
    }

    /// Issue #183: handoff can arrive between the two polls in the biased select.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handoff_between_watch_and_permit_polls_queues_in_background() {
        let tasks = Tasks::new();
        let background = tasks
            .background_slots
            .clone()
            .acquire_many_owned(MAX_RUNNING as u32)
            .await
            .unwrap();
        let (handoff, handed_off) = tokio::sync::watch::channel(false);
        let coordinator = tasks.spawn_coordinator(
            "script",
            "serve",
            futures_util::future::pending::<Done>(),
            Instant::now(),
            None,
            handoff,
        );
        for _ in 0..MAX_RUNNING {
            let id = tasks.spawn_awaited(
                "bash",
                "serve",
                futures_util::future::pending::<Done>(),
                Instant::now(),
                handed_off.clone(),
            );
            state_is(&tasks, id, State::Running).await;
        }
        assert_eq!(tasks.slots.available_permits(), 0);

        let (paused, pause) = tokio::sync::oneshot::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        let (waiting_for_background, background_wait) = tokio::sync::oneshot::channel();
        let background_slots = tasks.background_slots.clone();
        let id = tasks.spawn_owned(
            "bash".into(),
            "late".into(),
            async move { Done::ok(background_slots.available_permits().to_string()) },
            Instant::now(),
            false,
            Pool::Awaited(handed_off),
            Origin {
                before_foreground_acquire: Some(Box::new(move || {
                    paused.send(()).unwrap();
                    // Pause within this poll; yielding would poll the watch again.
                    resumed.recv_timeout(Duration::from_secs(5)).unwrap();
                })),
                waiting_for_background: Some(waiting_for_background),
                ..Origin::default()
            },
        );
        tokio::time::timeout(Duration::from_secs(2), pause)
            .await
            .expect("worker did not poll foreground acquisition")
            .unwrap();
        assert!(!tasks.promote(coordinator).is_error);
        let foreground = tokio::time::timeout(
            Duration::from_secs(2),
            tasks.slots.clone().acquire_many_owned(MAX_RUNNING as u32),
        )
        .await
        .expect("running siblings did not release foreground permits")
        .unwrap();
        drop(foreground);
        resume.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), background_wait)
            .await
            .expect("worker did not wait for a background permit")
            .expect("worker exited without waiting for a background permit");
        assert_eq!(tasks.state(id), Some(State::Queued));
        assert_eq!(tasks.slots.available_permits(), MAX_RUNNING);
        drop(background);

        let done = tokio::time::timeout(Duration::from_secs(2), tasks.wait_result(id))
            .await
            .expect("worker did not start after a background permit freed");
        assert_eq!(
            done.text,
            (MAX_RUNNING - 1).to_string(),
            "the call must hold a background permit while it runs"
        );
    }

    /// Calls a background coordinator starts are background work in every
    /// respect: like direct background calls, long-lived ones hold background
    /// permits while they run and can fill that pool, so later background work
    /// queues; the foreground pool stays free.
    #[tokio::test]
    async fn calls_of_background_coordinators_hold_background_permits_while_they_run() {
        let tasks = Tasks::new();
        let (handoff, handed_off) = tokio::sync::watch::channel(false);
        let coordinator = tasks.spawn_coordinator(
            "script",
            "serve",
            futures_util::future::pending::<Done>(),
            Instant::now(),
            None,
            handoff,
        );
        assert!(!tasks.promote(coordinator).is_error);
        for _ in 0..MAX_RUNNING {
            let id = tasks.spawn_awaited(
                "bash",
                "serve",
                futures_util::future::pending::<Done>(),
                Instant::now(),
                handed_off.clone(),
            );
            state_is(&tasks, id, State::Running).await;
        }
        assert_eq!(tasks.background_slots.available_permits(), 0);
        assert_eq!(tasks.slots.available_permits(), MAX_RUNNING);
        let later = tasks.spawn("bash", "later", async { Done::ok("ran") });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(tasks.state(later), Some(State::Queued));
    }

    /// Promoted before it started, foreground work waits for a background
    /// permit instead of a foreground one.
    #[tokio::test]
    async fn handed_off_queued_work_waits_for_a_background_permit() {
        let tasks = Tasks::new();
        let foreground = tasks
            .slots
            .clone()
            .acquire_many_owned(MAX_RUNNING as u32)
            .await
            .unwrap();
        let background = tasks
            .background_slots
            .clone()
            .acquire_many_owned(MAX_RUNNING as u32)
            .await
            .unwrap();
        let id = tasks.spawn_foreground("bash", "late", async { Done::ok("ran") }, Instant::now());
        let receipt: serde_json::Value = serde_json::from_str(&tasks.promote(id).text).unwrap();
        assert_eq!(receipt["status"], "queued");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(tasks.state(id), Some(State::Queued));
        drop(background);
        let done = tokio::time::timeout(Duration::from_secs(2), tasks.wait_result(id))
            .await
            .expect("handed-off queued work still waited for a foreground permit");
        assert_eq!(done.text, "ran");
        assert_eq!(tasks.slots.available_permits(), 0);
        drop(foreground);
    }

    #[tokio::test]
    async fn explicit_background_gets_a_receipt_even_if_already_ready() {
        let tasks = Tasks::new();
        let (tx, mut events) = crate::event::channel();
        tasks.report_to(tx);
        let id =
            tasks.spawn_foreground("bash", "build", async { Done::ok("built") }, Instant::now());
        state_is(&tasks, id, State::Finished).await;
        for _ in 0..2 {
            let receipt = tasks.promote(id);
            let value: serde_json::Value = serde_json::from_str(&receipt.text).unwrap();
            assert_eq!(value["future_id"], tasks.public_id(id));
            assert_eq!(value["status"], "finished");
            assert!(!receipt.is_error);
        }
        assert!(tasks.notification_eligible(id));
        assert!(matches!(
            events.try_recv(),
            Ok(Event::Task {
                state: State::Finished,
                ..
            })
        ));
        assert!(events.try_recv().is_err(), "promotion announced twice");
        assert_eq!(tasks.wait_result(id).await.text, "built");
        assert!(tasks.promote(id).is_error);
        assert!(tasks.promote(999).is_error);
    }

    #[tokio::test]
    async fn foreground_results_are_consumed_once_without_becoming_visible() {
        let tasks = Tasks::new();
        let ready = tasks.spawn_foreground(
            "bash",
            "build",
            async { Done::err("failed") },
            Instant::now(),
        );
        state_is(&tasks, ready, State::Failed).await;
        assert_eq!(tasks.result_or_state(ready).unwrap().text, "failed");
        assert!(tasks.list().is_empty());
        assert_eq!(tasks.state(ready), None);
        assert!(tasks.wait_result(ready).await.is_error);

        let (release, wait) = tokio::sync::oneshot::channel();
        let pending = tasks.spawn_foreground(
            "bash",
            "build",
            async {
                wait.await.unwrap();
                Done::ok("built")
            },
            Instant::now(),
        );
        assert!(tasks.result_or_state(pending).is_err());
        assert!(tasks.list().is_empty());
        release.send(()).unwrap();
        assert_eq!(tasks.wait_result(pending).await.text, "built");
        assert_eq!(tasks.state(pending), None);
    }

    #[tokio::test]
    async fn active_observers_suppress_markers_and_last_drop_wakes_inbox() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "build", async { Done::ok("built") });
        let first = tasks.observe(id);
        let second = tasks.observe(id);
        state_is(&tasks, id, State::Finished).await;
        assert!(!tasks.notification_eligible(id));
        assert!(tasks.take_notification(id).is_none());
        drop(first);
        assert!(!tasks.notification_eligible(id));
        let mut changes = tasks.inbox.subscribe_changes();
        drop(second);
        assert!(changes.changed().now_or_never().unwrap().is_ok());
        assert!(tasks.take_notification(id).is_some());
        assert!(!tasks.notification_eligible(id));
        assert!(tasks.take_notification(id).is_none());
        assert_eq!(tasks.wait_result(id).await.text, "built");
    }

    /// A marker drained while its task is observed is not lost: the last
    /// observer to go queues it again (#117, H1).
    #[tokio::test]
    async fn a_marker_drained_while_observed_is_queued_again() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "build", async { Done::ok("built") });
        let first = tasks.observe(id);
        let second = tasks.observe(id);
        state_is(&tasks, id, State::Finished).await;
        assert_eq!(tasks.inbox.drain(), [crate::inbox::Entry::TaskFinished(id)]);
        assert!(tasks.take_notification(id).is_none());
        drop(first);
        assert!(tasks.inbox.drain().is_empty());
        drop(second);
        assert_eq!(tasks.inbox.drain(), [crate::inbox::Entry::TaskFinished(id)]);
        assert!(tasks.take_notification(id).is_some());
    }

    /// An owed marker whose result is collected before the last observer
    /// goes is not queued again.
    #[tokio::test]
    async fn an_owed_marker_collected_while_observed_is_not_queued_again() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "build", async { Done::ok("built") });
        let observation = tasks.observe(id);
        state_is(&tasks, id, State::Finished).await;
        assert_eq!(tasks.inbox.drain(), [crate::inbox::Entry::TaskFinished(id)]);
        assert!(tasks.take_notification(id).is_none());
        assert_eq!(tasks.wait_result(id).await.text, "built");
        drop(observation);
        assert!(tasks.inbox.drain().is_empty());
    }

    #[tokio::test]
    async fn confirming_a_prepared_batch_keeps_facts_appended_during_the_write() {
        let tasks = Tasks::new();
        let gate = tasks.begin_result("c1");
        let journal = crate::process::Journal::new(Some(std::path::Path::new("fixture.jsonl")));
        let first = tasks.spawn_in(
            journal.clone().with_result_gate(Some(gate.clone())),
            "build",
            "{}",
            std::future::pending(),
            Instant::now(),
        );
        assert!(!tasks.promote(first).is_error);
        let batch = tasks.prepare_facts(&["c1"]);
        assert!(
            matches!(batch.facts.as_slice(), [crate::durable::Fact::TaskStarted(task)] if task.id == tasks.public_id(first))
        );
        assert!(!gate.ready());

        let second = tasks.spawn_in(
            journal,
            "build",
            "{}",
            std::future::pending(),
            Instant::now(),
        );
        assert!(!tasks.promote(second).is_error);
        tasks.confirm_facts(&batch);
        assert!(gate.ready());
        assert!(
            matches!(tasks.take_facts(&[]).facts.as_slice(), [crate::durable::Fact::TaskStarted(task)] if task.id == tasks.public_id(second))
        );
    }

    /// #103: a `TaskSettled` that waits for no call (a teardown's, a reported
    /// loss) still never rides a batch before its task's `TaskStarted`
    /// (`Bruh.Lifecycle.TaskFacts.fixed_started_first`).
    #[tokio::test]
    async fn a_task_settled_by_no_call_waits_for_its_task_started() {
        let tasks = Tasks::new();
        let journal = crate::process::Journal::new(Some(std::path::Path::new("/j.jsonl")))
            .with_result_gate(Some(tasks.begin_result("s2")));
        let id = tasks.spawn_in(
            journal,
            "hang",
            "{}",
            std::future::pending(),
            Instant::now(),
        );
        assert!(!tasks.promote(id).is_error);
        // Outside any call of the agent.
        assert!(tasks.cancel(id));
        assert!(tasks.take_facts(&["n1"]).facts.is_empty());
        let facts = tasks.take_facts(&["s2"]).facts;
        assert!(
            matches!(
                facts.as_slice(),
                [
                    crate::durable::Fact::TaskStarted(_),
                    crate::durable::Fact::TaskSettled { .. }
                ]
            ),
            "{facts:?}"
        );
    }

    #[tokio::test]
    async fn reusing_a_call_id_does_not_inherit_the_first_result_gate() {
        let tasks = Tasks::new();
        let journal = crate::process::Journal::new(Some(std::path::Path::new("/j.jsonl")));
        let first = journal.clone().with_result_gate(Some(tasks.begin_result("c")));
        assert!(tasks.take_facts(&["c"]).facts.is_empty());
        let second = journal.with_result_gate(Some(tasks.begin_result("c")));

        let mut handles = Vec::new();
        for origin in [first, second] {
            let id = tasks.spawn_in(origin, "hang", "{}", std::future::pending(), Instant::now());
            assert!(!tasks.promote(id).is_error);
            handles.push(tasks.public_id(id));
        }
        for (result, id) in [(&[][..], &handles[0]), (&["c"][..], &handles[1])] {
            let facts = tasks.take_facts(result).facts;
            assert!(matches!(facts.as_slice(), [crate::durable::Fact::TaskStarted(task)] if &task.id == id));
        }
    }

    #[tokio::test]
    async fn a_cancelling_invocation_holds_the_settlement_and_the_call_spool() {
        let tasks = Tasks::new();
        let journal = crate::process::Journal::new(Some(std::path::Path::new("/j.jsonl")));
        let id = tasks.spawn_in(journal.clone().with_call("c1"), "bash", "{}", std::future::pending(), Instant::now());
        assert!(!tasks.promote(id).is_error);
        assert_eq!(tasks.take_facts(&["c1"]).facts.len(), 1);
        let cancelling = journal.with_result_gate(Some(tasks.begin_result("cancel")));
        assert!(cancelling.enter(async { tasks.cancel(id) }).await);
        let unrelated = tasks.take_facts(&["sibling"]);
        assert!(unrelated.facts.is_empty() && unrelated.spools.is_empty());
        assert!(tasks.holds_spool("c1"), "call-spool cleanup must wait too");
        let settled = tasks.take_facts(&["cancel"]);
        assert!(matches!(settled.facts.as_slice(), [crate::durable::Fact::TaskSettled { .. }]));
        assert_eq!(settled.spools, crate::spool::task_spools("c1"));
        assert!(!tasks.holds_spool("c1"));
    }

    #[tokio::test]
    async fn collecting_before_observer_drop_leaves_a_stale_marker() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "build", async { Done::ok("built") });
        let observation = tasks.observe(id);
        assert_eq!(tasks.wait_result(id).await.text, "built");
        drop(observation);
        assert!(!tasks.notification_eligible(id));
        // Observing an unknown future id cannot underflow a later task's count.
        let unknown = tasks.observe(id + 1);
        tasks.spawn("bash", "build", async { Done::ok("next") });
        drop(unknown);
    }

    #[tokio::test]
    async fn foreground_work_requires_an_execution_slot() {
        let tasks = Tasks::new();
        let _slots = tasks
            .slots
            .clone()
            .acquire_many_owned(MAX_RUNNING as u32)
            .await
            .unwrap();
        let blocked =
            tasks.spawn_foreground("bash", "build", async { Done::ok("built") }, Instant::now());
        tokio::task::yield_now().await;
        assert_eq!(tasks.state(blocked), Some(State::Queued));
        assert!(tasks.cancel(blocked));
    }

    #[tokio::test]
    async fn concurrent_collectors_consume_the_result_only_once() {
        let tasks = Tasks::new();
        let (release, wait) = tokio::sync::oneshot::channel();
        let id = tasks.spawn("bash", "build", async {
            wait.await.unwrap();
            Done::ok("built")
        });
        let results = async { tokio::join!(tasks.wait_result(id), tasks.wait_result(id)) };
        let (a, b) = tokio::join!(results, async {
            tokio::task::yield_now().await;
            release.send(()).unwrap();
        })
        .0;
        // Consumed once; the second collector is told so, and still gets it.
        assert_eq!(
            [&a, &b].iter().filter(|done| done.text == "built").count(),
            1
        );
        let again = if a.text == "built" { b } else { a };
        assert!(!again.is_error, "{}", again.text);
        assert!(
            again.text.contains("was collected before"),
            "{}",
            again.text
        );
        assert!(again.text.ends_with("\nbuilt"), "{}", again.text);
        assert_eq!(again.code_value(true).unwrap(), "built");
    }

    #[tokio::test]
    async fn a_failed_result_collected_again_is_the_same_failure() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "q", async {
            Done::err("timed out after 5ms and was stopped")
        });
        let first = tasks.wait_result(id).await;
        let second = tasks.wait_result(id).await;
        assert!(first.is_error && second.is_error);
        for result in [first, second] {
            assert_eq!(
                result.code_value(true).unwrap_err(),
                "timed out after 5ms and was stopped"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_wakes_waiters() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "build", std::future::pending());
        let waiting = tasks.wait_result(id);
        tokio::pin!(waiting);
        assert!(waiting.as_mut().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(tasks.cancel(id));
        let done = waiting.await;
        assert!(done.is_error);
        assert_eq!(
            done.text,
            format!("task {} was cancelled", tasks.public_id(id))
        );
        assert_eq!(done.elapsed, Some(Duration::from_secs(10)));
        assert!(tasks.take(id).is_none());
        assert!(tasks.wait_result(999).await.is_error);

        let id = tasks.spawn("bash", "build", std::future::pending());
        let waiting = tasks.wait_result(id);
        tokio::pin!(waiting);
        assert!(waiting.as_mut().now_or_never().is_none());
        tasks.abort_all();
        assert!(waiting.await.text.contains("was cancelled"));
    }

    #[tokio::test]
    async fn a_panicking_future_becomes_a_failed_result_and_releases_capacity() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "build", async { panic!("broken worker") });
        let done = tasks.wait_result(id).await;
        assert!(done.is_error);
        assert!(done.text.contains("panicked: broken worker"));
        assert_eq!(tasks.state(id), Some(State::Failed));
        assert_eq!(tasks.background_slots.available_permits(), MAX_RUNNING);

        let fg =
            tasks.spawn_foreground("bash", "fg", async { panic!("broken fg") }, Instant::now());
        let done = tasks.wait_result(fg).await;
        assert!(done.is_error);
        assert!(done.text.contains("panicked: broken fg"));
        assert_eq!(tasks.slots.available_permits(), MAX_RUNNING);
    }

    #[tokio::test]
    async fn dropping_the_last_owner_aborts_pending_futures() {
        struct Dropped(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        let tasks = Tasks::new();
        let (dropped, wait) = tokio::sync::oneshot::channel();
        let guard = Dropped(Some(dropped));
        let id = tasks.spawn("bash", "build", async move {
            let _guard = guard;
            std::future::pending::<Done>().await
        });
        state_is(&tasks, id, State::Running).await;
        drop(tasks);
        tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_finished_task_keeps_its_result_until_collected() {
        let t = Tasks::new();
        let id = t.spawn("bash", "{}", async { Done::ok("built") });
        settle().await;

        assert_eq!(t.state(id), Some(State::Finished));
        assert_eq!(
            t.take(id),
            Some(Done {
                elapsed: t.elapsed(id),
                ..Done::ok("built")
            })
        );
        // Collected once. A second collect has nothing left to give.
        assert_eq!(t.take(id), None);
    }

    #[tokio::test]
    async fn a_failing_task_is_failed_rather_than_finished() {
        let t = Tasks::new();
        let id = t.spawn("bash", "{}", async { Done::err("exit 1") });
        settle().await;

        assert_eq!(t.state(id), Some(State::Failed));
        assert_eq!(
            t.take_notification(id),
            Some(Notification {
                id: t.public_id(id),
                tool: "bash".into(),
                state: State::Failed,
                lost: false,
            })
        );
    }

    #[tokio::test]
    async fn completion_is_notified_once_without_consuming_its_result() {
        let t = Tasks::new();
        let id = t.spawn("bash", "{}", async { Done::ok("built") });
        settle().await;

        assert_eq!(
            t.take_notification(id),
            Some(Notification {
                id: t.public_id(id),
                tool: "bash".into(),
                state: State::Finished,
                lost: false,
            })
        );
        assert_eq!(t.take_notification(id), None, "completion woke twice");
        assert_eq!(
            t.take(id),
            Some(Done {
                elapsed: t.elapsed(id),
                ..Done::ok("built")
            })
        );
    }

    #[tokio::test]
    async fn a_result_collected_before_the_boundary_needs_no_notification() {
        let t = Tasks::new();
        let id = t.spawn("bash", "{}", async { Done::ok("built") });
        settle().await;

        assert_eq!(
            t.take(id),
            Some(Done {
                elapsed: t.elapsed(id),
                ..Done::ok("built")
            })
        );
        assert_eq!(t.take_notification(id), None);
    }

    /// Cancelling has to stop the work, and a task cancelled mid-flight must
    /// not later report itself finished when its future unwinds.
    #[tokio::test]
    async fn cancelling_stops_it_and_it_stays_cancelled() {
        let t = Tasks::new();
        let id = t.spawn("bash", "{}", async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Done::ok("should never be seen")
        });

        assert!(t.cancel(id));
        settle().await;

        assert_eq!(t.state(id), Some(State::Cancelled));
        assert_eq!(t.take(id), None);
        // Already stopped; cancelling again is not an error, it is a no-op.
        assert!(!t.cancel(id));
    }

    #[tokio::test]
    async fn running_counts_only_the_unfinished() {
        let t = Tasks::new();
        t.spawn("bash", "{}", async { Done::ok("fast") });
        let slow = t.spawn("bash", "{}", async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Done::ok("")
        });
        settle().await;

        assert_eq!(t.running(), 1);
        t.cancel(slow);
        assert_eq!(t.running(), 0);
    }

    /// The two numbers a status line shows mean different things: one is
    /// happening, the other is waiting to be picked up.
    #[tokio::test]
    async fn the_tally_separates_running_from_collectable() {
        let t = Tasks::new();
        t.spawn("bash", "{}", async { Done::ok("finished") });
        t.spawn("bash", "{}", async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Done::ok("")
        });
        settle().await;

        assert_eq!(
            t.tally(),
            Tally {
                running: 1,
                ready: 1
            }
        );

        // Collecting clears the actionable half and leaves the other alone.
        let done = t.list().len();
        assert_eq!(done, 2);
        for id in 1..=2 {
            t.take(id);
        }
        assert_eq!(
            t.tally(),
            Tally {
                running: 1,
                ready: 0
            }
        );
    }

    /// The architecture in one test: core emits, a listener hears.
    ///
    /// A background task finishing is the only thing in the system that happens
    /// without a turn driving it, so a frontend blocked on the keyboard has no
    /// other way to learn about it. Without this it showed a stale count until
    /// the user pressed a key.
    #[tokio::test]
    async fn a_task_reports_its_whole_life_to_a_listener() {
        let (tx, mut rx) = crate::event::channel();
        let t = Tasks::new();
        t.report_to(tx);

        let id = t.spawn("sleep", "{}", async { Done::ok("slept") });
        settle().await;

        let mut seen = Vec::new();
        while let Ok(crate::event::Event::Task {
            id: got,
            state,
            result,
            ..
        }) = rx.try_recv()
        {
            assert_eq!(got, id);
            seen.push((state, result));
        }

        let states: Vec<State> = seen.iter().map(|(s, _)| *s).collect();
        assert_eq!(states, vec![State::Queued, State::Running, State::Finished]);
        // And the result rides the ending, so a listener need not go and ask.
        assert_eq!(
            seen.last().unwrap().1,
            Some(Box::new(Done {
                elapsed: t.elapsed(id),
                ..Done::ok("slept")
            }))
        );
    }

    /// A cancelled task is an ending too: something was outstanding and now is
    /// not, which is exactly what a status bar has to stop showing.
    #[tokio::test]
    async fn cancelling_is_reported() {
        let (tx, mut rx) = crate::event::channel();
        let t = Tasks::new();
        t.report_to(tx);

        let id = t.spawn("sleep", "{}", async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Done::ok("")
        });
        t.cancel(id);
        settle().await;

        let mut states = Vec::new();
        while let Ok(crate::event::Event::Task { state, .. }) = rx.try_recv() {
            states.push(state);
        }
        assert!(
            states.contains(&State::Cancelled),
            "no cancellation reported: {states:?}"
        );
    }

    /// Fifty background tasks asked for, fifty accepted, and only `MAX_RUNNING`
    /// executing in the background pool.
    ///
    /// The cap used to refuse: past the limit a call ran in the foreground
    /// instead, so `background: true` meant something different depending on
    /// how busy the agent happened to be, and the caller was handed a finished
    /// result where it had asked for a handle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn everything_is_accepted_and_only_the_cap_runs_at_once() {
        let t = Tasks::new();
        let ids: Vec<u64> = (0..50)
            .map(|_| {
                t.spawn("sleep", "{}", async {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    Done::ok("done")
                })
            })
            .collect();

        assert_eq!(ids.len(), 50);
        assert_eq!(t.running(), 50, "some were turned away");

        // Let the slots fill.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let started = t.list().iter().filter(|l| l.contains("running")).count();
        assert_eq!(started, MAX_RUNNING, "the cap did not bound execution");

        let queued = t.list().iter().filter(|l| l.contains("queued")).count();
        assert_eq!(queued, 50 - MAX_RUNNING);
    }

    /// A task cancelled before a slot came free must never start.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_a_queued_task_stops_it_before_it_runs() {
        let t = Tasks::new();
        let long: Vec<u64> = (0..MAX_RUNNING)
            .map(|_| {
                t.spawn("sleep", "{}", async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Done::ok("")
                })
            })
            .collect();
        // This one cannot have a slot: they are all taken.
        let waiting = t.spawn("sleep", "{}", async { Done::ok("should never run") });

        assert_eq!(t.state(waiting), Some(State::Queued));
        assert!(t.cancel(waiting));

        // Free every slot and give the queue a chance to drain.
        for id in long {
            t.cancel(id);
        }
        settle().await;

        assert_eq!(t.state(waiting), Some(State::Cancelled));
        assert_eq!(t.take(waiting), None, "a cancelled task produced a result");
    }

    #[tokio::test(start_paused = true)]
    async fn task_duration_includes_queue_time_and_freezes_before_collection() {
        let t = Tasks::new();
        let (events, mut rx) = crate::event::channel();
        t.report_to(events);
        let slots = t
            .background_slots
            .clone()
            .acquire_many_owned(MAX_RUNNING as u32)
            .await
            .unwrap();
        let (release, wait) = tokio::sync::oneshot::channel();
        let id = t.spawn("bash", "build", async {
            wait.await.unwrap();
            Done::ok("built")
        });
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(t.state(id), Some(State::Queued));
        assert_eq!(t.elapsed(id), None);
        drop(slots);
        tokio::task::yield_now().await;
        assert_eq!(t.state(id), Some(State::Running));
        tokio::time::advance(Duration::from_secs(30)).await;
        release.send(()).unwrap();
        tokio::task::yield_now().await;

        let expected = Duration::from_secs(90);
        assert_eq!(t.elapsed(id), Some(expected));
        let summary = format!("{} finished 1m30s — build", t.public_id(id));
        assert_eq!(t.list().as_slice(), std::slice::from_ref(&summary));
        let completed = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| match event {
                Event::Task {
                    state: State::Finished,
                    result,
                    ..
                } => result,
                _ => None,
            })
            .unwrap();
        assert_eq!(completed.elapsed, Some(expected));

        tokio::time::advance(Duration::from_secs(600)).await;
        assert_eq!(t.take(id), Some(*completed));
        assert_eq!(t.elapsed(id), Some(expected));
        assert_eq!(t.list(), [summary]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_and_cancelled_tasks_keep_their_duration() {
        let t = Tasks::new();
        let (release, wait) = tokio::sync::oneshot::channel();
        let failed = t.spawn("bash", "false", async {
            wait.await.unwrap();
            Done::err("exit 1")
        });
        let cancelled = t.spawn("sleep", "{}", std::future::pending());
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(30)).await;
        release.send(()).unwrap();
        assert!(t.cancel(cancelled));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(300)).await;

        let result = t.take(failed).unwrap();
        assert!(result.is_error);
        assert_eq!(result.elapsed, Some(Duration::from_secs(30)));
        assert_eq!(t.elapsed(cancelled), Some(Duration::from_secs(30)));
        assert!(t.take(cancelled).is_none());
        assert!(t.list().iter().all(|line| line.contains("30s —")));
    }

    #[tokio::test]
    async fn abort_all_stops_everything() {
        let t = Tasks::new();
        for _ in 0..3 {
            t.spawn("bash", "{}", async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Done::ok("")
            });
        }
        assert_eq!(t.running(), 3);

        t.abort_all();

        assert_eq!(t.running(), 0);
        assert!(!t.scope().is_closed(), "turn cancellation closed its owner");
        let next = t.spawn("bash", "next turn", async { Done::ok("still admitted") });
        assert_eq!(t.wait_result(next).await.text, "still admitted");
    }

    #[tokio::test]
    async fn background_tasks_do_not_starve_foreground_calls() {
        let tasks = Tasks::new();
        let mut bg = Vec::new();
        for i in 0..MAX_RUNNING {
            let id = tasks.spawn("bash", format!("service {i}"), std::future::pending());
            state_is(&tasks, id, State::Running).await;
            bg.push(id);
        }
        assert_eq!(tasks.background_slots.available_permits(), 0);

        let fg = tasks.spawn_foreground(
            "bash",
            "curl localhost:3000",
            async { Done::ok("healthy") },
            Instant::now(),
        );
        let done = tokio::time::timeout(Duration::from_secs(2), tasks.wait_result(fg))
            .await
            .expect("foreground work must not queue behind full background slots");
        assert_eq!(done.text, "healthy");

        for id in bg {
            assert!(tasks.cancel(id));
        }
    }
}
