use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Notify, oneshot};

struct Clock {
    wall: Mutex<SystemTime>,
}
impl Clock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            wall: Mutex::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000)),
        })
    }
    fn set(&self, seconds: u64) {
        *self.wall.lock().unwrap() = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    }
}
impl QuotaClock for Clock {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn wall_time(&self) -> SystemTime {
        *self.wall.lock().unwrap()
    }
}
enum Step {
    Ready(QuotaFetch),
    Hold(oneshot::Receiver<QuotaFetch>),
}
struct Source {
    auth: Mutex<Result<u64, QuotaError>>,
    auth_calls: AtomicUsize,
    calls: AtomicUsize,
    dropped: AtomicUsize,
    active: AtomicUsize,
    started: Notify,
    steps: Mutex<VecDeque<Step>>,
}
impl Source {
    fn new(steps: impl IntoIterator<Item = Step>) -> Arc<Self> {
        Arc::new(Self {
            auth: Mutex::new(Ok(1)),
            auth_calls: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            started: Notify::new(),
            steps: Mutex::new(steps.into_iter().collect()),
        })
    }
    async fn read(self: &Arc<Self>, cache: &QuotaCache<u64>, refresh: QuotaRefresh) -> QuotaReport {
        let auth = self.clone();
        let source = self.clone();
        cache
            .read(
                refresh,
                move || {
                    let auth = auth.clone();
                    async move {
                        auth.auth_calls.fetch_add(1, Ordering::SeqCst);
                        auth.auth.lock().unwrap().clone().map(|identity| QuotaAuth {
                            identity,
                            credentials: (),
                        })
                    }
                },
                move |()| {
                    let source = source.clone();
                    async move {
                        source.calls.fetch_add(1, Ordering::SeqCst);
                        source.active.fetch_add(1, Ordering::SeqCst);
                        let _drop = SourceDrop(source.clone());
                        let step = source
                            .steps
                            .lock()
                            .unwrap()
                            .pop_front()
                            .expect("unexpected source fetch");
                        source.started.notify_one();
                        match step {
                            Step::Ready(result) => result,
                            Step::Hold(held) => held.await.expect("release held source"),
                        }
                    }
                },
            )
            .await
    }
    async fn started(&self, count: usize) {
        while self.calls.load(Ordering::SeqCst) < count {
            self.started.notified().await;
        }
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}
struct SourceDrop(Arc<Source>);
impl Drop for SourceDrop {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        self.0.dropped.fetch_add(1, Ordering::SeqCst);
    }
}
fn success(label: &str) -> QuotaFetch {
    let mut meter = QuotaMeter::unknown();
    meter.source_label = Some(label.to_owned());
    QuotaFetch::Success(vec![meter])
}
fn failure(kind: QuotaErrorKind) -> Step {
    Step::Ready(QuotaFetch::Failed(QuotaError::new(kind)))
}
fn assert_contract(report: &QuotaReport) {
    report.validate().unwrap();
}
fn spawn(
    cache: Arc<QuotaCache<u64>>,
    source: Arc<Source>,
    refresh: QuotaRefresh,
) -> tokio::task::JoinHandle<QuotaReport> {
    tokio::spawn(async move { source.read(&cache, refresh).await })
}
async fn waiters(cache: &QuotaCache<u64>, count: usize) {
    for _ in 0..100 {
        if cache
            .inner
            .state
            .lock()
            .unwrap()
            .flight
            .as_ref()
            .is_some_and(|flight| flight.waiters == count)
        {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("waiter did not join shared production future");
}

#[tokio::test(start_paused = true)]
async fn hits_keep_observation_and_ttl_then_replace_atomically() {
    let clock = Clock::new();
    let cache = QuotaCache::with_clock(clock.clone());
    let source = Source::new([
        Step::Ready(success("old")),
        Step::Ready(QuotaFetch::Success(vec![])),
    ]);
    let first = source.read(&cache, QuotaRefresh::IfStale).await;
    assert_contract(&first);
    assert_eq!(first.fresh_for, Some(TTL));
    tokio::time::advance(Duration::from_secs(59)).await;
    clock.set(1_059);
    let hit = source.read(&cache, QuotaRefresh::IfStale).await;
    assert_eq!(source.calls(), 1);
    assert_eq!(
        hit.snapshot.as_ref().unwrap().observed_at,
        first.snapshot.unwrap().observed_at
    );
    assert_eq!(hit.age, Some(Duration::from_secs(59)));
    assert_eq!(hit.fresh_for, Some(Duration::from_secs(1)));
    tokio::time::advance(Duration::from_secs(1)).await;
    let replaced = source.read(&cache, QuotaRefresh::IfStale).await;
    assert_eq!(source.calls(), 2);
    assert!(replaced.snapshot.unwrap().meters.is_empty());
}

#[tokio::test(start_paused = true)]
async fn concurrent_cold_and_refresh_share_complete_source() {
    let cache = Arc::new(QuotaCache::with_clock(Clock::new()));
    let (release, held) = oneshot::channel();
    let (release_refresh, held_refresh) = oneshot::channel();
    let source = Source::new([Step::Hold(held), Step::Hold(held_refresh)]);
    let a = spawn(cache.clone(), source.clone(), QuotaRefresh::IfStale);
    source.started(1).await;
    let b = spawn(cache.clone(), source.clone(), QuotaRefresh::Refresh);
    waiters(&cache, 2).await;
    assert_eq!(source.calls(), 1);
    release.send(success("first")).ok().unwrap();
    assert_eq!(a.await.unwrap(), b.await.unwrap());
    assert_eq!(source.calls(), 1);
    let cooldown = source.read(&cache, QuotaRefresh::Refresh).await;
    assert_eq!(cooldown.status, QuotaStatus::Ready);
    assert_eq!(source.calls(), 1);
    tokio::time::advance(MIN_INTERVAL).await;
    let a = spawn(cache.clone(), source.clone(), QuotaRefresh::Refresh);
    source.started(2).await;
    let b = spawn(cache.clone(), source.clone(), QuotaRefresh::Refresh);
    waiters(&cache, 2).await;
    release_refresh.send(success("new")).ok().unwrap();
    assert_eq!(a.await.unwrap(), b.await.unwrap());
    assert_eq!(source.calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn failed_refresh_stays_failed_inside_original_ttl() {
    let clock = Clock::new();
    let cache = QuotaCache::with_clock(clock.clone());
    let source = Source::new([
        Step::Ready(success("good")),
        failure(QuotaErrorKind::Transport),
        Step::Ready(success("recovered")),
    ]);
    let good = source.read(&cache, QuotaRefresh::IfStale).await;
    tokio::time::advance(MIN_INTERVAL).await;
    clock.set(1_005);
    let failed = source.read(&cache, QuotaRefresh::Refresh).await;
    assert_contract(&failed);
    assert!(matches!(failed.status, QuotaStatus::Failed(_)));
    assert_eq!(failed.snapshot, good.snapshot);
    assert_eq!(failed.age, Some(MIN_INTERVAL));
    assert_eq!(failed.fresh_for, Some(Duration::ZERO));
    let hit = source.read(&cache, QuotaRefresh::IfStale).await;
    assert_eq!(hit, failed);
    assert_eq!(source.calls(), 2);
    tokio::time::advance(MIN_INTERVAL).await;
    assert_eq!(
        source.read(&cache, QuotaRefresh::IfStale).await.status,
        QuotaStatus::Ready
    );
    assert_eq!(source.calls(), 3);
}

#[tokio::test(start_paused = true)]
async fn reset_shortens_monotonic_freshness_and_wall_rollback_never_extends_it() {
    let clock = Clock::new();
    let cache = QuotaCache::with_clock(clock.clone());
    let mut meter = QuotaMeter::unknown();
    meter.resets_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_050));
    let source = Source::new([Step::Ready(QuotaFetch::Success(vec![meter]))]);
    assert_eq!(
        source.read(&cache, QuotaRefresh::IfStale).await.fresh_for,
        Some(Duration::from_secs(50))
    );
    clock.set(1_040);
    assert_eq!(
        source.read(&cache, QuotaRefresh::IfStale).await.fresh_for,
        Some(Duration::from_secs(10))
    );
    clock.set(900);
    tokio::time::advance(Duration::from_secs(2)).await;
    let rollback = source.read(&cache, QuotaRefresh::IfStale).await;
    assert_eq!(rollback.fresh_for, Some(Duration::from_secs(8)));
    assert_eq!(rollback.age, Some(Duration::from_secs(2)));
    assert_eq!(source.calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn success_with_old_reset_cannot_create_tight_refresh_loop() {
    let cache = QuotaCache::with_clock(Clock::new());
    let mut meter = QuotaMeter::unknown();
    meter.resets_at = Some(SystemTime::UNIX_EPOCH);
    let source = Source::new([
        Step::Ready(QuotaFetch::Success(vec![meter.clone()])),
        Step::Ready(QuotaFetch::Success(vec![meter])),
    ]);
    let stale = source.read(&cache, QuotaRefresh::IfStale).await;
    assert_eq!(stale.status, QuotaStatus::Ready);
    assert_eq!(stale.fresh_for, Some(Duration::ZERO));
    for _ in 0..10 {
        source.read(&cache, QuotaRefresh::Refresh).await;
    }
    assert_eq!(source.calls(), 1);
    tokio::time::advance(MIN_INTERVAL).await;
    source.read(&cache, QuotaRefresh::IfStale).await;
    assert_eq!(source.calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn retry_advice_is_bounded_and_failure_backoff_increases() {
    let clock = Clock::new();
    let cache = QuotaCache::with_clock(clock.clone());
    let mut error = QuotaError::new(QuotaErrorKind::RateLimited);
    error.retry_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(100_000));
    let source = Source::new([
        Step::Ready(QuotaFetch::Failed(error)),
        failure(QuotaErrorKind::Transport),
        Step::Ready(success("ok")),
    ]);
    let failed = source.read(&cache, QuotaRefresh::Refresh).await;
    assert_contract(&failed);
    assert!(failed.snapshot.is_none());
    for _ in 0..10 {
        source.read(&cache, QuotaRefresh::Refresh).await;
    }
    tokio::time::advance(Duration::from_secs(299)).await;
    source.read(&cache, QuotaRefresh::Refresh).await;
    assert_eq!(source.calls(), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    source.read(&cache, QuotaRefresh::Refresh).await;
    assert_eq!(source.calls(), 2);
    tokio::time::advance(MIN_INTERVAL).await;
    source.read(&cache, QuotaRefresh::Refresh).await;
    assert_eq!(source.calls(), 2);
    tokio::time::advance(MIN_INTERVAL).await;
    assert_eq!(
        source.read(&cache, QuotaRefresh::Refresh).await.status,
        QuotaStatus::Ready
    );
    assert_eq!(source.calls(), 3);
}

#[tokio::test(start_paused = true)]
async fn cancellation_of_one_reader_preserves_other_and_final_reader_drops_work() {
    let cache = Arc::new(QuotaCache::with_clock(Clock::new()));
    let (release, held) = oneshot::channel();
    let source = Source::new([Step::Hold(held)]);
    let a = spawn(cache.clone(), source.clone(), QuotaRefresh::IfStale);
    source.started(1).await;
    let b = spawn(cache.clone(), source.clone(), QuotaRefresh::IfStale);
    waiters(&cache, 2).await;
    a.abort();
    assert!(a.await.unwrap_err().is_cancelled());
    assert_eq!(source.active.load(Ordering::SeqCst), 1);
    release.send(success("shared")).ok().unwrap();
    assert_eq!(b.await.unwrap().status, QuotaStatus::Ready);
    assert_eq!(source.dropped.load(Ordering::SeqCst), 1);
    tokio::time::advance(MIN_INTERVAL).await;
    let (_release, held) = oneshot::channel();
    source.steps.lock().unwrap().push_back(Step::Hold(held));
    let last = spawn(cache.clone(), source.clone(), QuotaRefresh::Refresh);
    source.started(2).await;
    last.abort();
    assert!(last.await.unwrap_err().is_cancelled());
    assert_eq!(source.active.load(Ordering::SeqCst), 0);
    assert_eq!(source.dropped.load(Ordering::SeqCst), 2);
    assert!(cache.inner.state.lock().unwrap().flight.is_none());
    assert_eq!(Arc::strong_count(&cache.inner), 1);
}

#[tokio::test(start_paused = true)]
async fn shutdown_wakes_readers_and_releases_owned_future() {
    let cache = Arc::new(QuotaCache::with_clock(Clock::new()));
    let (_release, held) = oneshot::channel();
    let source = Source::new([Step::Hold(held)]);
    let reader = spawn(cache.clone(), source.clone(), QuotaRefresh::Refresh);
    source.started(1).await;
    cache.close();
    let closed = reader.await.unwrap();
    assert_contract(&closed);
    assert!(matches!(closed.status, QuotaStatus::Unavailable(_)));
    assert!(closed.snapshot.is_none());
    assert_eq!(source.active.load(Ordering::SeqCst), 0);
    assert_eq!(Arc::strong_count(&cache.inner), 1);
    source.read(&cache, QuotaRefresh::Refresh).await;
    assert_eq!(source.calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn auth_loss_clears_same_account_and_identity_swap_checks_before_hit() {
    let cache = QuotaCache::with_clock(Clock::new());
    let source = Source::new([
        Step::Ready(success("private-old")),
        Step::Ready(success("private-new")),
        Step::Ready(success("reauthenticated")),
    ]);
    source.read(&cache, QuotaRefresh::IfStale).await;
    *source.auth.lock().unwrap() = Ok(2);
    let changed_during_cooldown = source.read(&cache, QuotaRefresh::IfStale).await;
    assert!(changed_during_cooldown.snapshot.is_none());
    assert_eq!(source.calls(), 1);
    tokio::time::advance(MIN_INTERVAL).await;
    let new = source.read(&cache, QuotaRefresh::IfStale).await;
    assert_eq!(source.calls(), 2);
    assert_eq!(
        new.snapshot.unwrap().meters[0].source_label.as_deref(),
        Some("private-new")
    );
    *source.auth.lock().unwrap() = Err(QuotaError::new(QuotaErrorKind::AuthenticationRequired));
    let lost = source.read(&cache, QuotaRefresh::IfStale).await;
    assert_contract(&lost);
    assert!(lost.snapshot.is_none());
    assert_eq!(source.calls(), 2);
    *source.auth.lock().unwrap() = Ok(2);
    let restored_during_cooldown = source.read(&cache, QuotaRefresh::IfStale).await;
    assert!(restored_during_cooldown.snapshot.is_none());
    assert_eq!(source.calls(), 2);
    tokio::time::advance(MIN_INTERVAL).await;
    let restored = source.read(&cache, QuotaRefresh::IfStale).await;
    assert_eq!(
        restored.snapshot.unwrap().meters[0].source_label.as_deref(),
        Some("reauthenticated")
    );
}

#[tokio::test(start_paused = true)]
async fn identity_changes_during_source_reject_both_late_success_and_failure() {
    for result in [
        success("must-not-publish"),
        QuotaFetch::Failed(QuotaError::new(QuotaErrorKind::Transport)),
    ] {
        let cache = Arc::new(QuotaCache::with_clock(Clock::new()));
        let (release, held) = oneshot::channel();
        let source = Source::new([Step::Hold(held)]);
        let reader = spawn(cache.clone(), source.clone(), QuotaRefresh::Refresh);
        source.started(1).await;
        *source.auth.lock().unwrap() = Ok(2);
        release.send(result).ok().unwrap();
        let rejected = reader.await.unwrap();
        assert_contract(&rejected);
        assert!(matches!(rejected.status, QuotaStatus::Unavailable(_)));
        assert!(rejected.snapshot.is_none());
        assert_eq!(source.calls(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn deadline_drops_source_and_clears_unverifiable_old_snapshot() {
    let cache = Arc::new(QuotaCache::with_clock(Clock::new()));
    let (_release, held) = oneshot::channel();
    let source = Source::new([Step::Ready(success("old")), Step::Hold(held)]);
    source.read(&cache, QuotaRefresh::IfStale).await;
    tokio::time::advance(MIN_INTERVAL).await;
    let reader = spawn(cache.clone(), source.clone(), QuotaRefresh::Refresh);
    source.started(2).await;
    tokio::time::advance(DEADLINE).await;
    let timed_out = reader.await.unwrap();
    assert_eq!(
        timed_out.status,
        QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::Timeout))
    );
    assert!(timed_out.snapshot.is_none());
    assert_eq!(source.active.load(Ordering::SeqCst), 0);
    source.read(&cache, QuotaRefresh::Refresh).await;
    assert_eq!(source.calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn timely_source_timeout_with_verified_auth_retains_failed_stale_data() {
    let cache = QuotaCache::with_clock(Clock::new());
    let source = Source::new([
        Step::Ready(success("old")),
        failure(QuotaErrorKind::Timeout),
    ]);
    let old = source.read(&cache, QuotaRefresh::IfStale).await;
    tokio::time::advance(MIN_INTERVAL).await;
    let failed = source.read(&cache, QuotaRefresh::Refresh).await;
    assert_eq!(
        failed.status,
        QuotaStatus::Failed(QuotaError::new(QuotaErrorKind::Timeout))
    );
    assert_eq!(failed.snapshot, old.snapshot);
    assert_eq!(failed.fresh_for, Some(Duration::ZERO));
}

#[tokio::test(start_paused = true)]
async fn initial_auth_is_inside_deadline_and_never_fetches() {
    let cache = QuotaCache::<u64>::with_clock(Clock::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let fetch_calls = calls.clone();
    let report = cache
        .read(
            QuotaRefresh::Refresh,
            || async { std::future::pending::<Result<QuotaAuth<u64, ()>, QuotaError>>().await },
            move |()| {
                fetch_calls.fetch_add(1, Ordering::SeqCst);
                async { success("unused") }
            },
        )
        .await;
    assert_eq!(
        report.status,
        QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::Timeout))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn unrelated_provider_instances_do_not_share_cache() {
    let source = Source::new([Step::Ready(success("one")), Step::Ready(success("two"))]);
    let one = QuotaCache::with_clock(Clock::new());
    let two = QuotaCache::with_clock(Clock::new());
    source.read(&one, QuotaRefresh::IfStale).await;
    source.read(&two, QuotaRefresh::IfStale).await;
    assert_eq!(source.calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn post_source_auth_deadline_cannot_reset_same_identity_cooldown() {
    let cache = QuotaCache::with_clock(Clock::new());
    let auth_calls = Arc::new(AtomicUsize::new(0));
    let fetch_calls = Arc::new(AtomicUsize::new(0));
    let resolve = {
        let calls = auth_calls.clone();
        move || {
            let calls = calls.clone();
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                    std::future::pending::<()>().await;
                }
                Ok(QuotaAuth {
                    identity: 1_u64,
                    credentials: (),
                })
            }
        }
    };
    let fetch = {
        let calls = fetch_calls.clone();
        move |()| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { success("good") }
        }
    };
    let timed_out = cache
        .read(QuotaRefresh::Refresh, resolve.clone(), fetch.clone())
        .await;
    assert_eq!(
        timed_out.status,
        QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::Timeout))
    );
    assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);
    assert!(
        cache
            .read(QuotaRefresh::Refresh, resolve.clone(), fetch.clone())
            .await
            .snapshot
            .is_none()
    );
    assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(4)).await;
    cache
        .read(QuotaRefresh::Refresh, resolve.clone(), fetch.clone())
        .await;
    assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        cache
            .read(QuotaRefresh::Refresh, resolve, fetch)
            .await
            .status,
        QuotaStatus::Ready
    );
    assert_eq!(fetch_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn close_cancels_initial_auth_and_closed_reads_do_not_resolve_auth() {
    let cache = Arc::new(QuotaCache::<u64>::with_clock(Clock::new()));
    let started = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let resolve = {
        let started = started.clone();
        let calls = calls.clone();
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            started.notify_one();
            async { std::future::pending::<Result<QuotaAuth<u64, ()>, QuotaError>>().await }
        }
    };
    let reader = {
        let cache = cache.clone();
        let resolve = resolve.clone();
        tokio::spawn(async move {
            cache
                .read(QuotaRefresh::Refresh, resolve, |()| async {
                    success("unused")
                })
                .await
        })
    };
    started.notified().await;
    cache.close();
    assert!(reader.await.unwrap().snapshot.is_none());
    cache
        .read(QuotaRefresh::Refresh, resolve, |()| async {
            success("unused")
        })
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn concurrent_unverified_timeout_and_auth_errors_have_same_terminal_report() {
    for error in [QuotaErrorKind::Timeout, QuotaErrorKind::PermissionDenied] {
        let cache = Arc::new(QuotaCache::with_clock(Clock::new()));
        let (release, held) = oneshot::channel();
        let source = Source::new([Step::Hold(held)]);
        let a = spawn(cache.clone(), source.clone(), QuotaRefresh::Refresh);
        source.started(1).await;
        let b = spawn(cache.clone(), source.clone(), QuotaRefresh::Refresh);
        waiters(&cache, 2).await;
        if error == QuotaErrorKind::Timeout {
            tokio::time::advance(DEADLINE).await;
        } else {
            *source.auth.lock().unwrap() = Err(QuotaError::new(error));
            release.send(success("unverified")).ok().unwrap();
        }
        let a = a.await.unwrap();
        let b = b.await.unwrap();
        assert_eq!(a, b);
        assert_eq!(a.status, QuotaStatus::Unavailable(QuotaError::new(error)));
        assert!(a.snapshot.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn new_identity_cancels_old_epoch_without_old_failure_overwriting_new_success() {
    let cache = Arc::new(QuotaCache::with_clock(Clock::new()));
    let (release_old, held_old) = oneshot::channel();
    let source = Source::new([Step::Hold(held_old), Step::Ready(success("new-account"))]);
    let old = spawn(cache.clone(), source.clone(), QuotaRefresh::Refresh);
    source.started(1).await;
    *source.auth.lock().unwrap() = Ok(2);
    let invalidated = source.read(&cache, QuotaRefresh::IfStale).await;
    assert!(invalidated.snapshot.is_none());
    assert_eq!(source.calls(), 1);
    tokio::time::advance(MIN_INTERVAL).await;
    let new = source.read(&cache, QuotaRefresh::IfStale).await;
    assert_eq!(new.status, QuotaStatus::Ready);
    assert_eq!(
        new.snapshot.as_ref().unwrap().meters[0]
            .source_label
            .as_deref(),
        Some("new-account")
    );
    assert_eq!(source.calls(), 2);
    release_old
        .send(QuotaFetch::Failed(QuotaError::new(
            QuotaErrorKind::Transport,
        )))
        .ok();
    let rejected = old.await.unwrap();
    assert!(rejected.snapshot.is_none());
    assert!(matches!(rejected.status, QuotaStatus::Unavailable(_)));
    assert_eq!(source.read(&cache, QuotaRefresh::IfStale).await, new);
    assert_eq!(source.active.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn initial_auth_and_source_share_one_absolute_deadline() {
    let cache = Arc::new(QuotaCache::with_clock(Clock::new()));
    let (release_auth, held_auth) = oneshot::channel::<()>();
    let auth = Arc::new(Mutex::new(Some(held_auth)));
    let auth_started = Arc::new(Notify::new());
    let (release_fetch, held_fetch) = oneshot::channel::<QuotaFetch>();
    let held_fetch = Arc::new(Mutex::new(Some(held_fetch)));
    let fetch_started = Arc::new(Notify::new());
    let reader = {
        let cache = cache.clone();
        let auth_started = auth_started.clone();
        let fetch_started = fetch_started.clone();
        tokio::spawn(async move {
            cache
                .read(
                    QuotaRefresh::Refresh,
                    move || {
                        let held = auth.lock().unwrap().take();
                        let started = auth_started.clone();
                        async move {
                            started.notify_one();
                            if let Some(held) = held {
                                held.await.unwrap();
                            }
                            Ok(QuotaAuth {
                                identity: 1_u64,
                                credentials: (),
                            })
                        }
                    },
                    move |()| {
                        let held = held_fetch.lock().unwrap().take().unwrap();
                        let started = fetch_started.clone();
                        async move {
                            started.notify_one();
                            held.await.unwrap()
                        }
                    },
                )
                .await
        })
    };
    auth_started.notified().await;
    tokio::time::advance(Duration::from_secs(4)).await;
    release_auth.send(()).unwrap();
    fetch_started.notified().await;
    tokio::time::advance(Duration::from_secs(6)).await;
    let timeout = reader.await.unwrap();
    assert_eq!(
        timeout.status,
        QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::Timeout))
    );
    assert!(release_fetch.send(success("too-late")).is_err());
}

#[tokio::test(start_paused = true)]
async fn malformed_complete_projection_fails_atomically_and_auth_source_failure_clears_data() {
    let cache = QuotaCache::with_clock(Clock::new());
    let mut invalid = QuotaMeter::unknown();
    invalid.source_label = Some("x".repeat(super::super::MAX_TEXT_BYTES + 1));
    let source = Source::new([
        Step::Ready(success("last-good")),
        Step::Ready(QuotaFetch::Success(vec![QuotaMeter::unknown(), invalid])),
        failure(QuotaErrorKind::AuthenticationRequired),
    ]);
    let good = source.read(&cache, QuotaRefresh::IfStale).await;
    tokio::time::advance(MIN_INTERVAL).await;
    let failed = source.read(&cache, QuotaRefresh::Refresh).await;
    assert_eq!(
        failed.status,
        QuotaStatus::Failed(QuotaError::new(QuotaErrorKind::InvalidResponse))
    );
    assert_eq!(failed.snapshot, good.snapshot);
    assert_eq!(failed.fresh_for, Some(Duration::ZERO));
    tokio::time::advance(MIN_INTERVAL).await;
    let auth_failed = source.read(&cache, QuotaRefresh::Refresh).await;
    assert_eq!(
        auth_failed.status,
        QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::AuthenticationRequired))
    );
    assert!(auth_failed.snapshot.is_none());
}

#[tokio::test(start_paused = true)]
async fn reset_cap_is_frozen_at_source_receipt_before_auth_verification_and_wall_rollback() {
    let clock = Clock::new();
    let cache = Arc::new(QuotaCache::with_clock(clock.clone()));
    let (release, held) = oneshot::channel::<()>();
    let held = Arc::new(Mutex::new(Some(held)));
    let auth_calls = Arc::new(AtomicUsize::new(0));
    let verifying = Arc::new(Notify::new());
    let reader = {
        let cache = cache.clone();
        let verifying = verifying.clone();
        tokio::spawn(async move {
            cache
                .read(
                    QuotaRefresh::Refresh,
                    move || {
                        let call = auth_calls.fetch_add(1, Ordering::SeqCst);
                        let held = if call == 1 {
                            held.lock().unwrap().take()
                        } else {
                            None
                        };
                        let verifying = verifying.clone();
                        async move {
                            if let Some(held) = held {
                                verifying.notify_one();
                                held.await.unwrap();
                            }
                            Ok(QuotaAuth {
                                identity: 1_u64,
                                credentials: (),
                            })
                        }
                    },
                    |()| async {
                        let mut meter = QuotaMeter::unknown();
                        meter.resets_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_003));
                        QuotaFetch::Success(vec![meter])
                    },
                )
                .await
        })
    };
    verifying.notified().await;
    clock.set(900);
    tokio::time::advance(Duration::from_secs(1)).await;
    release.send(()).unwrap();
    let verified = reader.await.unwrap();
    assert_eq!(
        verified.snapshot.unwrap().observed_at,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000)
    );
    assert_eq!(verified.age, Some(Duration::from_secs(1)));
    assert_eq!(verified.fresh_for, Some(Duration::from_secs(2)));
}

#[tokio::test(start_paused = true)]
async fn ready_late_source_cannot_win_expired_absolute_deadline() {
    let cache = QuotaCache::with_clock(Clock::new());
    let (release, held) = oneshot::channel();
    let source = Source::new([Step::Hold(held)]);
    let mut read = Box::pin(source.read(&cache, QuotaRefresh::Refresh));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    assert_eq!(source.calls(), 1);
    tokio::time::advance(DEADLINE).await;
    release.send(success("late-ready")).ok().unwrap();
    let report = read.await;
    assert_eq!(
        report.status,
        QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::Timeout))
    );
    assert!(report.snapshot.is_none());
    assert_eq!(source.active.load(Ordering::SeqCst), 0);
}
