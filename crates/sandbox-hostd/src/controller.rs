//! Bounded, level-triggered reconciliation. A key is queued or active exactly
//! once; changes during an active pass request one more pass. Only worker
//! forks perform slow work, never the shared host authority.
use crate::{backend::RuntimeExit, guest::GuestFailure, host::Host};
use anyhow::Result;
use futures_util::{FutureExt, Stream, StreamExt, stream};
use std::{
    collections::{HashMap, VecDeque, hash_map::RandomState},
    future::Future,
    hash::BuildHasher,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex, MutexGuard, Weak},
    time::Duration,
};
use tokio::{
    sync::{Mutex, OwnedMutexGuard, broadcast, mpsc, watch},
    task::{Id, JoinHandle, JoinSet},
    time::{Instant, MissedTickBehavior, interval_at, sleep_until},
};

const CAPACITY: usize = 1024;
const WORKERS: usize = 4;
const RESYNC: Duration = Duration::from_secs(10);

/// The daemon owns this controller and explicitly drains it before tearing
/// down runtimes. Dropping a caller or an RPC never cancels a worker's effects.
pub struct Controller {
    shared: Arc<Shared>,
    stop: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Controller {
    pub fn start(host: Arc<Mutex<Host>>) -> Arc<Self> {
        Self::start_driver(Arc::new(HostDriver { host }))
    }

    fn start_driver<D: Driver>(driver: Arc<D>) -> Arc<Self> {
        // The channel carries only wakeups. Keys and dirty bits live in the
        // bounded shared queue, so a full channel cannot lose an active dirty
        // mark or create an unbounded backlog of duplicate messages.
        let (wake, inbox) = mpsc::channel(1);
        let (stop, stopping) = watch::channel(false);
        let shared = Arc::new(Shared {
            queue: StdMutex::new(Queue::new()),
            locks: StdMutex::new(HashMap::new()),
            wake,
        });
        let task = tokio::spawn(run(driver, shared.clone(), inbox, stopping));
        Arc::new(Self {
            shared,
            stop,
            task: Mutex::new(Some(task)),
        })
    }

    /// Fast, synchronous admission. Overflow requests a catalog rescan; the
    /// persisted desired level, rather than the notification, owns the work.
    pub fn enqueue(&self, id: String) {
        self.shared.enqueue(id);
    }

    /// Serialize legacy side effects (snapshot/resource updates) with worker
    /// reconciliation. Never wait for this lock while holding the shared Host
    /// mutex. A worker's catalog connection may be forked before acquisition,
    /// but catalog state must be re-read under this lock before side effects.
    /// Waiting/held guards keep their lock alive; the index contains only weak
    /// references and is swept on insertion.
    pub async fn lock_sandbox(&self, id: &str) -> OwnedMutexGuard<()> {
        self.shared.sandbox_lock(id).lock_owned().await
    }

    /// Stop admission and drain accepted work, including an active dirty
    /// follow-up. Delayed retries become immediately eligible, but failures
    /// during the drain do not retry forever. This does not abort side effects.
    pub async fn shutdown(&self) {
        lock(&self.shared.queue).close(Instant::now());
        self.stop.send_replace(true);
        // Await in place: cancelling a shutdown caller must not detach the
        // handle or let another shutdown caller return before the drain.
        let mut task = self.task.lock().await;
        if let Some(handle) = task.as_mut() {
            let _ = handle.await;
            *task = None;
        }
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Shared {
    queue: StdMutex<Queue>,
    locks: StdMutex<HashMap<String, Weak<Mutex<()>>>>,
    wake: mpsc::Sender<()>,
}

impl Shared {
    fn enqueue(&self, id: String) {
        lock(&self.queue).enqueue(id, Instant::now());
        let _ = self.wake.try_send(());
    }

    fn sandbox_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut locks = lock(&self.locks);
        if let Some(existing) = locks.get(id).and_then(Weak::upgrade) {
            return existing;
        }
        locks.retain(|_, weak| weak.strong_count() != 0);
        let gate = Arc::new(Mutex::new(()));
        locks.insert(id.to_owned(), Arc::downgrade(&gate));
        gate
    }

    fn resync(&self) {
        let mut queue = lock(&self.queue);
        if !queue.closed {
            queue.resync = true;
        }
    }
}

struct Entry {
    active: bool,
    dirty: bool,
    failures: u32,
    due: Instant,
}

struct Queue {
    entries: HashMap<String, Entry>,
    // Includes delayed entries, each exactly once. A bounded scan rotates
    // delayed keys without allocating a timer/task or a stale heap entry.
    waiting: VecDeque<String>,
    resync: bool,
    closed: bool,
    jitter: RandomState,
}

impl Queue {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            waiting: VecDeque::new(),
            resync: true,
            closed: false,
            jitter: RandomState::new(),
        }
    }

    fn enqueue(&mut self, id: String, now: Instant) {
        if self.closed {
            return;
        }
        if let Some(entry) = self.entries.get_mut(&id) {
            if entry.active {
                entry.dirty = true;
            }
            // Queued work already reads the latest desired level. Do not let
            // repeated notifications bypass a failed key's backoff.
            return;
        }
        if self.entries.len() == CAPACITY {
            self.resync = true;
            return;
        }
        self.entries.insert(
            id.clone(),
            Entry {
                active: false,
                dirty: false,
                failures: 0,
                due: now,
            },
        );
        self.waiting.push_back(id);
    }

    fn take_ready(&mut self, now: Instant) -> Option<String> {
        for _ in 0..self.waiting.len() {
            let id = self.waiting.pop_front()?;
            let entry = self.entries.get_mut(&id).expect("waiting key is tracked");
            if entry.due <= now {
                entry.active = true;
                entry.dirty = false;
                return Some(id);
            }
            self.waiting.push_back(id);
        }
        None
    }

    fn complete(&mut self, id: &str, success: bool, now: Instant) {
        let Some(entry) = self.entries.get_mut(id) else {
            return;
        };
        let again = entry.dirty || (!success && !self.closed);
        if !again {
            self.entries.remove(id);
            return;
        }
        entry.active = false;
        entry.dirty = false;
        if success || self.closed {
            entry.failures = 0;
            entry.due = now;
        } else {
            entry.failures = entry.failures.saturating_add(1);
            let hash = self.jitter.hash_one((id, entry.failures));
            entry.due = now + retry_delay(entry.failures, hash);
        }
        self.waiting.push_back(id.to_owned());
    }

    fn next_due(&self) -> Option<Instant> {
        self.entries
            .values()
            .filter(|entry| !entry.active)
            .map(|entry| entry.due)
            .min()
    }

    fn close(&mut self, now: Instant) {
        self.closed = true;
        self.resync = false;
        for entry in self.entries.values_mut().filter(|entry| !entry.active) {
            entry.due = now;
        }
    }

    fn can_scan(&self, now: Instant) -> bool {
        !self.closed
            && (self.entries.len() < CAPACITY
                || self.waiting.iter().any(|id| {
                    let entry = &self.entries[id];
                    entry.failures != 0 && entry.due <= now
                }))
    }

    /// If every slot is occupied by failures, a later catalog key must still
    /// get a turn. Only already-due, failed, non-active work may be displaced;
    /// the periodic catalog round recovers it. Evicting a deferred retry would
    /// let the next rescan re-admit it early and bypass its backoff. Never
    /// discard an unattempted/active pass.
    fn scan_room(&mut self, now: Instant) -> bool {
        if self.closed {
            return false;
        }
        if self.entries.len() < CAPACITY {
            return true;
        }
        let Some(index) = self.waiting.iter().position(|id| {
            let entry = &self.entries[id];
            entry.failures != 0 && entry.due <= now
        }) else {
            return false;
        };
        let id = self.waiting.remove(index).expect("retry index exists");
        self.entries.remove(&id);
        true
    }
}

fn retry_delay(failures: u32, hash: u64) -> Duration {
    // Equal jitter: 1..2s, 2..4s, ... 15..30s. A randomized per-queue hasher
    // spreads keys without a PRNG dependency. Bounds include the jitter.
    let ceiling_ms = (1_u64 << failures.min(5)).min(30) * 1000;
    let floor_ms = (ceiling_ms / 2).max(1000);
    Duration::from_millis(floor_ms + hash % (ceiling_ms - floor_ms + 1))
}

/// Private seam keeps scheduler tests entirely in memory: no Host::open,
/// files, sockets, runtime commands or service operations.
trait Driver: Send + Sync + 'static {
    fn keys(&self) -> impl Future<Output = Result<Vec<String>>> + Send;
    fn reconcile(&self, id: String) -> impl Future<Output = Result<()>> + Send;
    fn runtime_events(&self) -> impl Future<Output = Vec<broadcast::Receiver<RuntimeExit>>> + Send;
    fn guest_events(&self) -> impl Future<Output = broadcast::Receiver<GuestFailure>> + Send;
    fn sandbox_for_incarnation(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<String>>> + Send;
}

struct HostDriver {
    host: Arc<Mutex<Host>>,
}

impl Driver for HostDriver {
    async fn keys(&self) -> Result<Vec<String>> {
        self.host.lock().await.controller_keys()
    }

    async fn reconcile(&self, id: String) -> Result<()> {
        let mut worker = self.host.lock().await.fork()?;
        worker.reconcile(&id).await
    }

    async fn runtime_events(&self) -> Vec<broadcast::Receiver<RuntimeExit>> {
        self.host.lock().await.runtime_events()
    }

    async fn guest_events(&self) -> broadcast::Receiver<GuestFailure> {
        self.host.lock().await.guest_events()
    }

    async fn sandbox_for_incarnation(&self, id: &str) -> Result<Option<String>> {
        self.host.lock().await.sandbox_for_incarnation(id)
    }
}

enum Signal {
    Runtime(RuntimeExit),
    Guest(GuestFailure),
    Resync,
}

type Signals = Pin<Box<dyn Stream<Item = Signal> + Send>>;

fn signals<T: Clone + Send + 'static>(
    receiver: broadcast::Receiver<T>,
    map: fn(T) -> Signal,
) -> Signals {
    Box::pin(stream::unfold(receiver, move |mut receiver| async move {
        let signal = match receiver.recv().await {
            Ok(event) => map(event),
            Err(broadcast::error::RecvError::Lagged(_)) => Signal::Resync,
            Err(broadcast::error::RecvError::Closed) => return None,
        };
        Some((signal, receiver))
    }))
}

#[derive(Default)]
struct Scan {
    active: bool,
    after: Option<String>,
}

impl Scan {
    // Catalog enumeration/sorting never holds the queue lock: enqueue stays
    // independent of the total catalog size. The locked fill visits at most
    // the bounded tracked keys plus one page of newly admitted keys.
    fn prepare(&self, mut keys: Vec<String>) -> Vec<String> {
        keys.sort_unstable();
        keys.dedup();
        let start = keys.partition_point(|id| self.after.as_ref().is_some_and(|after| id <= after));
        drop(keys.drain(..start));
        keys
    }

    fn fill(&mut self, keys: Vec<String>, queue: &mut Queue, now: Instant) {
        for id in keys {
            if !queue.entries.contains_key(&id) && !queue.scan_room(now) {
                return;
            }
            self.after = Some(id.clone());
            queue.enqueue(id, now);
        }
        self.active = false;
    }
}

async fn wait_due(due: Option<Instant>) {
    match due {
        Some(due) => sleep_until(due).await,
        None => std::future::pending().await,
    }
}

async fn run<D: Driver>(
    driver: Arc<D>,
    shared: Arc<Shared>,
    mut inbox: mpsc::Receiver<()>,
    mut stopping: watch::Receiver<bool>,
) {
    let mut sources: Vec<Signals> = driver
        .runtime_events()
        .await
        .into_iter()
        .map(|receiver| signals(receiver, Signal::Runtime))
        .collect();
    sources.push(signals(driver.guest_events().await, Signal::Guest));
    let mut events = stream::select_all(sources);
    let mut events_open = true;
    let mut periodic = interval_at(Instant::now() + RESYNC, RESYNC);
    periodic.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut workers = JoinSet::new();
    let mut tasks: HashMap<Id, String> = HashMap::new();
    let mut scan = Scan::default();
    let mut closing = false;
    loop {
        if !closing && *stopping.borrow() {
            closing = true;
            lock(&shared.queue).close(Instant::now());
        }
        if !closing {
            let scan_now = {
                let mut queue = lock(&shared.queue);
                if !scan.active && std::mem::take(&mut queue.resync) {
                    scan = Scan {
                        active: true,
                        after: None,
                    };
                }
                scan.active && queue.can_scan(Instant::now())
            };
            if scan_now {
                match driver.keys().await {
                    Ok(keys) => {
                        let keys = scan.prepare(keys);
                        scan.fill(keys, &mut lock(&shared.queue), Instant::now());
                    }
                    // A catalog error is retried by the periodic round, not a
                    // tight retry loop that would monopolize the scheduler.
                    Err(_) => scan.active = false,
                }
            }
        }
        while workers.len() < WORKERS {
            let Some(id) = lock(&shared.queue).take_ready(Instant::now()) else {
                break;
            };
            let task_id = id.clone();
            let driver = driver.clone();
            let shared = shared.clone();
            let task = workers.spawn(async move {
                let result = AssertUnwindSafe(async {
                    let _guard = shared.sandbox_lock(&task_id).lock_owned().await;
                    driver.reconcile(task_id.clone()).await
                })
                .catch_unwind()
                .await;
                (task_id, matches!(result, Ok(Ok(()))))
            });
            tasks.insert(task.id(), id);
        }
        if closing && workers.is_empty() && lock(&shared.queue).entries.is_empty() {
            return;
        }
        let due = (workers.len() < WORKERS)
            .then(|| lock(&shared.queue).next_due())
            .flatten();
        tokio::select! {
            _ = stopping.changed(), if !closing => {
                // A dropped controller also closes the watch channel. Drain
                // rather than spinning on a permanently closed receiver.
                closing = true;
                lock(&shared.queue).close(Instant::now());
            },
            _ = inbox.recv() => {},
            joined = workers.join_next_with_id(), if !workers.is_empty() => {
                match joined {
                    Some(Ok((task, (id, success)))) => {
                        tasks.remove(&task);
                        lock(&shared.queue).complete(&id, success, Instant::now());
                    }
                    Some(Err(error)) => {
                        if let Some(id) = tasks.remove(&error.id()) {
                            lock(&shared.queue).complete(&id, false, Instant::now());
                        }
                    }
                    None => {},
                }
            }
            _ = periodic.tick(), if !closing => shared.resync(),
            event = events.next(), if !closing && events_open => {
                match event {
                    Some(Signal::Runtime(event)) => {
                        match driver.sandbox_for_incarnation(&event.incarnation).await {
                            Ok(Some(id)) => shared.enqueue(id),
                            Ok(None) => {},
                            Err(_) => shared.resync(),
                        }
                    }
                    Some(Signal::Guest(event)) => {
                        match driver.sandbox_for_incarnation(&event.incarnation).await {
                            Ok(Some(id)) if id == event.sandbox => shared.enqueue(id),
                            Ok(_) => {},
                            Err(_) => shared.resync(),
                        }
                    }
                    Some(Signal::Resync) => shared.resync(),
                    None => events_open = false,
                }
            }
            _ = wait_due(due) => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        sync::Semaphore,
        time::{advance, timeout},
    };

    #[test]
    fn deduplicates_and_runs_one_dirty_follow_up() {
        let mut queue = Queue::new();
        let now = Instant::now();
        queue.enqueue("a".into(), now);
        queue.enqueue("a".into(), now);
        assert_eq!(queue.take_ready(now).as_deref(), Some("a"));
        for _ in 0..100 {
            queue.enqueue("a".into(), now);
        }
        assert_eq!(queue.entries.len(), 1);
        assert!(queue.take_ready(now).is_none());
        queue.complete("a", true, now);
        assert_eq!(queue.take_ready(now).as_deref(), Some("a"));
        queue.complete("a", true, now);
        assert!(queue.entries.is_empty());
        assert!(queue.waiting.is_empty());
    }

    #[test]
    fn bounds_admission_and_requests_recovery_on_overflow() {
        let mut queue = Queue::new();
        queue.resync = false;
        let now = Instant::now();
        for n in 0..CAPACITY {
            queue.enqueue(n.to_string(), now);
        }
        assert!(!queue.resync);
        assert_eq!(queue.take_ready(now).as_deref(), Some("0"));
        queue.enqueue("overflow".into(), now);
        queue.enqueue("0".into(), now);
        assert!(queue.resync);
        assert!(queue.entries["0"].dirty);
        assert_eq!(queue.entries.len(), CAPACITY);
        assert_eq!(queue.waiting.len(), CAPACITY - 1);
    }

    #[test]
    fn retries_are_bounded_and_notifications_do_not_bypass_backoff() {
        for failures in 1..100 {
            let ceiling_ms = (1_u64 << failures.min(5)).min(30) * 1000;
            let floor_ms = (ceiling_ms / 2).max(1000);
            assert_eq!(retry_delay(failures, 0), Duration::from_millis(floor_ms));
            assert_eq!(
                retry_delay(failures, ceiling_ms - floor_ms),
                Duration::from_millis(ceiling_ms),
            );
            for hash in [0, 1, u64::MAX / 2, u64::MAX] {
                let delay = retry_delay(failures, hash);
                assert!(
                    (Duration::from_millis(floor_ms)..=Duration::from_millis(ceiling_ms))
                        .contains(&delay)
                );
            }
        }
        let mut queue = Queue::new();
        let now = Instant::now();
        queue.enqueue("a".into(), now);
        queue.take_ready(now).unwrap();
        queue.complete("a", false, now);
        let due = queue.next_due().unwrap();
        assert!(due >= now + Duration::from_secs(1));
        queue.enqueue("a".into(), now);
        assert_eq!(queue.next_due(), Some(due));
        assert!(queue.take_ready(now).is_none());
        assert_eq!(queue.take_ready(due).as_deref(), Some("a"));
        queue.enqueue("a".into(), due);
        queue.complete("a", true, due);
        assert_eq!(queue.entries["a"].failures, 0);
    }

    #[test]
    fn shutdown_flushes_delays_and_drains_dirty_without_infinite_retry() {
        let mut queue = Queue::new();
        let now = Instant::now();
        queue.enqueue("a".into(), now);
        queue.take_ready(now).unwrap();
        queue.complete("a", false, now);
        queue.close(now);
        queue.enqueue("ignored".into(), now);
        assert_eq!(queue.take_ready(now).as_deref(), Some("a"));
        queue.complete("a", false, now);
        assert!(queue.entries.is_empty());

        let mut queue = Queue::new();
        queue.enqueue("dirty".into(), now);
        queue.take_ready(now).unwrap();
        queue.enqueue("dirty".into(), now);
        queue.close(now);
        queue.complete("dirty", false, now);
        assert_eq!(queue.take_ready(now).as_deref(), Some("dirty"));
        queue.complete("dirty", false, now);
        assert!(queue.entries.is_empty());
    }

    #[test]
    fn catalog_cursor_progresses_past_full_queue_and_failed_keys() {
        let now = Instant::now();
        let mut queue = Queue::new();
        let keys: Vec<_> = (0..CAPACITY + 2).map(|n| format!("{n:05}")).collect();
        let mut scan = Scan {
            active: true,
            after: None,
        };
        let page = scan.prepare(keys.clone());
        scan.fill(page, &mut queue, now);
        assert!(scan.active);
        assert_eq!(queue.entries.len(), CAPACITY);
        let id = queue.take_ready(now).unwrap();
        queue.complete(&id, false, now);
        let due = queue.entries[&id].due;
        assert!(!queue.can_scan(now));
        assert!(!queue.scan_room(now));
        let page = scan.prepare(keys.clone());
        scan.fill(page, &mut queue, now);
        assert_eq!(queue.entries[&id].due, due);
        assert_eq!(queue.entries[&id].failures, 1);
        assert!(!queue.entries.contains_key(&keys[CAPACITY]));
        assert!(queue.can_scan(due));
        assert!(queue.scan_room(due));
        let page = scan.prepare(keys.clone());
        scan.fill(page, &mut queue, due);
        assert!(queue.entries.contains_key(&keys[CAPACITY]));
        let id = queue.take_ready(now).unwrap();
        queue.complete(&id, true, due);
        let page = scan.prepare(keys);
        scan.fill(page, &mut queue, due);
        assert!(!scan.active);
        assert_eq!(queue.entries.len(), CAPACITY);
    }

    #[derive(Clone, Copy)]
    enum Outcome {
        Success,
        Error,
        Panic,
    }

    struct Fake {
        keys: StdMutex<Vec<String>>,
        outcomes: StdMutex<VecDeque<Outcome>>,
        scans: AtomicUsize,
        incarnations: StdMutex<HashMap<String, String>>,
        runtime: broadcast::Sender<RuntimeExit>,
        guest: broadcast::Sender<GuestFailure>,
        starts: mpsc::UnboundedSender<String>,
        permits: Semaphore,
        active: AtomicUsize,
        peak: AtomicUsize,
    }

    impl Fake {
        fn new(keys: &[&str]) -> (Arc<Self>, mpsc::UnboundedReceiver<String>) {
            let (starts, receiver) = mpsc::unbounded_channel();
            let (runtime, _) = broadcast::channel(8);
            let (guest, _) = broadcast::channel(8);
            (
                Arc::new(Self {
                    keys: StdMutex::new(keys.iter().map(|key| (*key).to_owned()).collect()),
                    outcomes: StdMutex::new(VecDeque::new()),
                    scans: AtomicUsize::new(0),
                    incarnations: StdMutex::new(HashMap::new()),
                    runtime,
                    guest,
                    starts,
                    permits: Semaphore::new(0),
                    active: AtomicUsize::new(0),
                    peak: AtomicUsize::new(0),
                }),
                receiver,
            )
        }
    }

    impl Driver for Fake {
        async fn keys(&self) -> Result<Vec<String>> {
            self.scans.fetch_add(1, Ordering::SeqCst);
            Ok(lock(&self.keys).clone())
        }

        async fn reconcile(&self, id: String) -> Result<()> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            let outcome = lock(&self.outcomes).pop_front().unwrap_or(Outcome::Success);
            self.starts.send(id).unwrap();
            self.permits.acquire().await.unwrap().forget();
            self.active.fetch_sub(1, Ordering::SeqCst);
            match outcome {
                Outcome::Success => Ok(()),
                Outcome::Error => anyhow::bail!("injected reconciliation failure"),
                Outcome::Panic => panic!("injected reconciliation panic"),
            }
        }

        async fn runtime_events(&self) -> Vec<broadcast::Receiver<RuntimeExit>> {
            vec![self.runtime.subscribe()]
        }

        async fn guest_events(&self) -> broadcast::Receiver<GuestFailure> {
            self.guest.subscribe()
        }

        async fn sandbox_for_incarnation(&self, id: &str) -> Result<Option<String>> {
            Ok(lock(&self.incarnations).get(id).cloned())
        }
    }

    async fn started(receiver: &mut mpsc::UnboundedReceiver<String>) -> String {
        timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn settled(controller: &Controller) {
        for _ in 0..100 {
            if lock(&controller.shared.queue).entries.is_empty() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("in-memory workers did not settle");
    }

    async fn pump() {
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
    }

    async fn deferred(controller: &Controller, id: &str, failures: u32) -> Instant {
        for _ in 0..100 {
            let due = {
                let queue = lock(&controller.shared.queue);
                queue
                    .entries
                    .get(id)
                    .filter(|entry| !entry.active && entry.failures == failures)
                    .map(|entry| entry.due)
            };
            if let Some(due) = due {
                return due;
            }
            tokio::task::yield_now().await;
        }
        panic!("worker did not schedule retry {failures} for {id}");
    }

    async fn retry_started(starts: &mut mpsc::UnboundedReceiver<String>, id: &str, due: Instant) {
        let remaining = due.duration_since(Instant::now());
        assert!(remaining >= Duration::from_millis(1));
        advance(remaining - Duration::from_millis(1)).await;
        pump().await;
        assert!(starts.try_recv().is_err(), "retry ran before its deadline");
        advance(Duration::from_millis(1)).await;
        assert_eq!(started(starts).await, id);
    }

    #[tokio::test(start_paused = true)]
    async fn worker_errors_and_panics_retry_autonomously_and_success_resets_backoff() {
        let (fake, mut starts) = Fake::new(&[]);
        lock(&fake.outcomes).extend([Outcome::Error, Outcome::Panic, Outcome::Success]);
        let controller = Controller::start_driver(fake.clone());
        let beginning = Instant::now();
        controller.enqueue("a".into());
        assert_eq!(started(&mut starts).await, "a");
        for failures in 1..=2 {
            let completed_at = Instant::now();
            fake.permits.add_permits(1);
            let due = deferred(&controller, "a", failures).await;
            let delay = due.duration_since(completed_at);
            let floor = Duration::from_secs(1 << (failures - 1));
            let ceiling = Duration::from_secs(1 << failures);
            assert!((floor..=ceiling).contains(&delay));
            // No hints, enqueue or catalog keys can recover this failed pass:
            // the worker result and its scheduler deadline must drive retry.
            retry_started(&mut starts, "a", due).await;
        }
        fake.permits.add_permits(1);
        settled(&controller).await;
        assert!(Instant::now() < beginning + RESYNC);
        assert_eq!(fake.scans.load(Ordering::SeqCst), 1);

        // A subsequent failure starts again at the first jittered interval,
        // rather than inheriting the prior error/panic streak.
        lock(&fake.outcomes).extend([Outcome::Error, Outcome::Success]);
        controller.enqueue("a".into());
        assert_eq!(started(&mut starts).await, "a");
        let completed_at = Instant::now();
        fake.permits.add_permits(1);
        let due = deferred(&controller, "a", 1).await;
        assert!(
            (Duration::from_secs(1)..=Duration::from_secs(2))
                .contains(&due.duration_since(completed_at))
        );
        retry_started(&mut starts, "a", due).await;
        fake.permits.add_permits(1);
        settled(&controller).await;
        controller.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_resync_and_duplicate_hints_preserve_deferred_retry() {
        let (fake, mut starts) = Fake::new(&["a"]);
        lock(&fake.outcomes).extend([Outcome::Error; 5]);
        lock(&fake.incarnations).insert("current".into(), "a".into());
        let controller = Controller::start_driver(fake.clone());
        assert_eq!(started(&mut starts).await, "a");
        for failures in 1..5 {
            fake.permits.add_permits(1);
            let due = deferred(&controller, "a", failures).await;
            retry_started(&mut starts, "a", due).await;
        }
        fake.permits.add_permits(1);
        let due = deferred(&controller, "a", 5).await;
        assert!(
            (Duration::from_secs(15)..=Duration::from_secs(30))
                .contains(&due.duration_since(Instant::now()))
        );
        let scans = fake.scans.load(Ordering::SeqCst);
        advance(RESYNC).await;
        pump().await;
        assert!(fake.scans.load(Ordering::SeqCst) > scans);
        assert_eq!(deferred(&controller, "a", 5).await, due);
        assert!(starts.try_recv().is_err());
        for _ in 0..20 {
            controller.enqueue("a".into());
        }
        fake.runtime
            .send(RuntimeExit {
                incarnation: "current".into(),
            })
            .unwrap();
        fake.guest
            .send(GuestFailure {
                sandbox: "a".into(),
                incarnation: "current".into(),
            })
            .unwrap();
        pump().await;
        assert_eq!(deferred(&controller, "a", 5).await, due);
        assert!(starts.try_recv().is_err());
        // Avoid a new catalog hint after this retry succeeds; convergence
        // should remove the key instead of requiring another explicit pass.
        lock(&fake.keys).clear();
        retry_started(&mut starts, "a", due).await;
        fake.permits.add_permits(1);
        settled(&controller).await;
        controller.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_flushes_a_real_failed_worker_and_stops_retrying() {
        let (fake, mut starts) = Fake::new(&[]);
        lock(&fake.outcomes).extend([Outcome::Error; 3]);
        let controller = Controller::start_driver(fake.clone());
        controller.enqueue("a".into());
        assert_eq!(started(&mut starts).await, "a");
        fake.permits.add_permits(1);
        let due = deferred(&controller, "a", 1).await;
        let now = Instant::now();
        assert!(due > now);
        let draining = {
            let controller = controller.clone();
            tokio::spawn(async move { controller.shutdown().await })
        };
        assert_eq!(started(&mut starts).await, "a");
        assert_eq!(Instant::now(), now, "shutdown waited for retry backoff");
        controller.enqueue("ignored".into());
        fake.permits.add_permits(1);
        timeout(Duration::from_secs(1), draining)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Instant::now(), now);
        assert!(starts.try_recv().is_err());
        assert!(lock(&controller.shared.queue).entries.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn lagged_runtime_and_guest_notifications_trigger_immediate_resync() {
        for guest in [false, true] {
            let (fake, mut starts) = Fake::new(&[]);
            let controller = Controller::start_driver(fake.clone());
            controller.enqueue("initial".into());
            assert_eq!(started(&mut starts).await, "initial");
            fake.permits.add_permits(1);
            settled(&controller).await;
            lock(&fake.keys).push("missed".into());
            let scans = fake.scans.load(Ordering::SeqCst);
            let now = Instant::now();
            // Every retained hint is stale. Only lag recovery can discover
            // the durable key before the ten-second periodic round.
            for _ in 0..32 {
                if guest {
                    fake.guest
                        .send(GuestFailure {
                            sandbox: "stale".into(),
                            incarnation: "stale".into(),
                        })
                        .unwrap();
                } else {
                    fake.runtime
                        .send(RuntimeExit {
                            incarnation: "stale".into(),
                        })
                        .unwrap();
                }
            }
            assert_eq!(started(&mut starts).await, "missed");
            assert_eq!(Instant::now(), now);
            assert!(fake.scans.load(Ordering::SeqCst) > scans);
            fake.permits.add_permits(1);
            controller.shutdown().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn workers_are_bounded_and_shutdown_drains_a_dirty_pass() {
        let (fake, mut starts) = Fake::new(&[]);
        let controller = Controller::start_driver(fake.clone());
        for id in ["a", "b", "c", "d", "e"] {
            controller.enqueue(id.into());
        }
        let mut first = Vec::new();
        for _ in 0..WORKERS {
            first.push(started(&mut starts).await);
        }
        assert!(first.iter().any(|id| id == "a"));
        assert!(starts.try_recv().is_err());
        for _ in 0..100 {
            controller.enqueue("a".into());
        }
        let draining = {
            let controller = controller.clone();
            tokio::spawn(async move { controller.shutdown().await })
        };
        tokio::task::yield_now().await;
        assert!(!draining.is_finished());
        fake.permits.add_permits(6);
        timeout(Duration::from_secs(1), draining)
            .await
            .unwrap()
            .unwrap();
        let mut rest = vec![started(&mut starts).await, started(&mut starts).await];
        rest.sort();
        assert_eq!(rest, ["a", "e"]);
        assert!(starts.try_recv().is_err());
        assert!(fake.peak.load(Ordering::SeqCst) <= WORKERS);
        controller.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn external_side_effects_share_worker_serialization_and_weak_locks_expire() {
        let (fake, mut starts) = Fake::new(&[]);
        let controller = Controller::start_driver(fake.clone());
        let guard = controller.lock_sandbox("a").await;
        controller.enqueue("a".into());
        controller.enqueue("b".into());
        assert_eq!(started(&mut starts).await, "b");
        assert!(starts.try_recv().is_err());
        drop(guard);
        assert_eq!(started(&mut starts).await, "a");
        fake.permits.add_permits(2);
        controller.shutdown().await;
        for n in 0..CAPACITY {
            drop(controller.lock_sandbox(&n.to_string()).await);
        }
        assert!(lock(&controller.shared.locks).len() <= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_resync_recovers_a_missed_notification() {
        let (fake, mut starts) = Fake::new(&["a"]);
        let controller = Controller::start_driver(fake.clone());
        assert_eq!(started(&mut starts).await, "a");
        fake.permits.add_permits(1);
        settled(&controller).await;
        // No runtime event is sent: catalog resync must still find this key.
        advance(RESYNC).await;
        assert_eq!(started(&mut starts).await, "a");
        fake.permits.add_permits(1);
        controller.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn exit_after_completion_enqueues_only_the_recorded_incarnation() {
        let (fake, mut starts) = Fake::new(&[]);
        lock(&fake.incarnations).insert("current".into(), "a".into());
        let controller = Controller::start_driver(fake.clone());
        controller.enqueue("a".into());
        assert_eq!(started(&mut starts).await, "a");
        fake.permits.add_permits(1);
        settled(&controller).await;
        fake.runtime
            .send(RuntimeExit {
                incarnation: "old".into(),
            })
            .unwrap();
        fake.runtime
            .send(RuntimeExit {
                incarnation: "current".into(),
            })
            .unwrap();
        assert_eq!(started(&mut starts).await, "a");
        fake.permits.add_permits(1);
        settled(&controller).await;
        assert!(starts.try_recv().is_err());
        controller.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn guest_failure_requires_matching_sandbox_and_incarnation() {
        let (fake, mut starts) = Fake::new(&[]);
        lock(&fake.incarnations).insert("current".into(), "a".into());
        let controller = Controller::start_driver(fake.clone());
        controller.enqueue("initial".into());
        assert_eq!(started(&mut starts).await, "initial");
        fake.permits.add_permits(1);
        settled(&controller).await;
        fake.guest
            .send(GuestFailure {
                sandbox: "a".into(),
                incarnation: "old".into(),
            })
            .unwrap();
        fake.guest
            .send(GuestFailure {
                sandbox: "b".into(),
                incarnation: "current".into(),
            })
            .unwrap();
        fake.guest
            .send(GuestFailure {
                sandbox: "a".into(),
                incarnation: "current".into(),
            })
            .unwrap();
        assert_eq!(started(&mut starts).await, "a");
        fake.permits.add_permits(1);
        settled(&controller).await;
        assert!(starts.try_recv().is_err());
        controller.shutdown().await;
    }
}
