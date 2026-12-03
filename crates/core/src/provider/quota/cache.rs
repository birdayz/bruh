//! Provider-owned, memory-only quota cache. Source/authentication closures own
//! protocol details; this module never discovers credentials or performs I/O.
use super::{
    QuotaError, QuotaErrorKind, QuotaMeter, QuotaRefresh, QuotaReport, QuotaSnapshot, QuotaStatus,
};
use futures_util::future::{BoxFuture, FutureExt, Shared};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::watch;
use tokio::time::Instant;

const TTL: Duration = Duration::from_secs(60);
const DEADLINE: Duration = Duration::from_secs(10);
const MIN_INTERVAL: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Injected clocks must share Tokio's monotonic timeline (including paused time).
/// Wall time may move independently. Neither clock supplies account identity.
pub trait QuotaClock: Send + Sync {
    fn now(&self) -> Instant;
    fn wall_time(&self) -> SystemTime;
}
struct SystemClock;
impl QuotaClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn wall_time(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Private provider-owned identity and credentials, never part of a report.
/// Identity equality must establish account/scope continuity, not just provider
/// name or access-token equality. Unproved continuity needs a different identity.
pub struct QuotaAuth<I, C> {
    pub identity: I,
    pub credentials: C,
}

/// One complete source projection; there is no incremental merge operation.
#[derive(Clone)]
pub enum QuotaFetch {
    Success(Vec<QuotaMeter>),
    Unavailable(QuotaError),
    Failed(QuotaError),
}

#[derive(Clone)]
enum Completion<I> {
    Verified {
        identity: I,
        result: QuotaFetch,
        received: Instant,
        wall: SystemTime,
    },
    Unverified(QuotaError),
    Cancelled,
}
struct Flight<I> {
    id: u64,
    epoch: u64,
    waiters: usize,
    cancel: watch::Sender<bool>,
    future: Shared<BoxFuture<'static, Completion<I>>>,
}
struct Observation {
    snapshot: QuotaSnapshot,
    received: Instant,
    fresh_until: Instant,
}
struct State<I> {
    identity: Option<I>,
    epoch: u64,
    serial: u64,
    observation: Option<Observation>,
    status: QuotaStatus,
    eligible: Instant,
    failures: u32,
    flight: Option<Flight<I>>,
    closed: bool,
}
struct Inner<I> {
    state: Mutex<State<I>>,
    clock: Arc<dyn QuotaClock>,
    closed: watch::Sender<bool>,
}

/// Keep one cache inside each quota-capable provider instance. Work is a shared
/// future polled by its readers, not a detached task. Dropping the last reader
/// drops the source future; closing the cache also wakes remaining readers.
pub struct QuotaCache<I> {
    inner: Arc<Inner<I>>,
}
impl<I: Clone + Eq + Send + Sync + 'static> Default for QuotaCache<I> {
    fn default() -> Self {
        Self::new()
    }
}
impl<I: Clone + Eq + Send + Sync + 'static> QuotaCache<I> {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock))
    }

    pub fn with_clock(clock: Arc<dyn QuotaClock>) -> Self {
        let now = clock.now();
        let (closed, _) = watch::channel(false);
        Self {
            inner: Arc::new(Inner {
                clock,
                closed,
                state: Mutex::new(State {
                    identity: None,
                    epoch: 0,
                    serial: 0,
                    observation: None,
                    status: QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::NoData)),
                    eligible: now,
                    failures: 0,
                    flight: None,
                    closed: false,
                }),
            }),
        }
    }

    /// Resolve existing authentication before every cache hit and after a source
    /// read. The first resolver, source, and final verification share an absolute
    /// ten-second deadline. If that deadline prevents continuity verification,
    /// the result is `Unavailable(Timeout)` without a snapshot. A source's timely
    /// `Failed(Timeout)` can retain stale data after successful verification.
    /// Closures must be cancellation-safe, must not spawn detached work, and must
    /// capture lean auth/source context, never the provider/cache owning this
    /// future (which would create an ownership cycle). The provider alone proves
    /// identity continuity and redacts error detail. Failed/unavailable
    /// authentication always clears old data.
    pub async fn read<C, R, RF, F, FF>(
        &self,
        refresh: QuotaRefresh,
        resolve: R,
        fetch: F,
    ) -> QuotaReport
    where
        C: Send + 'static,
        R: Fn() -> RF + Clone + Send + Sync + 'static,
        RF: Future<Output = Result<QuotaAuth<I, C>, QuotaError>> + Send + 'static,
        F: Fn(C) -> FF + Send + Sync + 'static,
        FF: Future<Output = QuotaFetch> + Send + 'static,
    {
        let deadline = self.inner.clock.now() + DEADLINE;
        let mut closed = self.inner.closed.subscribe();
        if *closed.borrow() {
            return unavailable(QuotaErrorKind::NoData);
        }
        let mut auth = tokio::select! {
            biased;
            _ = closed.changed() => return unavailable(QuotaErrorKind::NoData),
            auth = tokio::time::timeout_at(deadline, resolve()) =>
                auth.unwrap_or_else(|_| Err(QuotaError::new(QuotaErrorKind::Timeout))),
        };
        if self.inner.clock.now() >= deadline {
            auth = Err(QuotaError::new(QuotaErrorKind::Timeout));
        }
        let (future, guard) = {
            let mut state = self.inner.state.lock().unwrap();
            let now = self.inner.clock.now();
            if state.closed {
                return unavailable(QuotaErrorKind::NoData);
            }
            let auth = match auth {
                Ok(auth) => auth,
                Err(error) => {
                    invalidate(&mut state);
                    state.status = QuotaStatus::Unavailable(error.clone());
                    backoff(&mut state, &error, self.inner.clock.as_ref());
                    return report(&mut state, self.inner.clock.as_ref());
                }
            };
            if state.identity.as_ref() != Some(&auth.identity) {
                if state.flight.is_some() {
                    state.eligible = state.eligible.max(now + MIN_INTERVAL);
                }
                invalidate(&mut state);
                state.identity = Some(auth.identity.clone());
                state.status = QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::NoData));
            }
            let current = report(&mut state, self.inner.clock.as_ref());
            if state.flight.is_none() {
                if (refresh == QuotaRefresh::IfStale
                    && matches!(state.status, QuotaStatus::Ready)
                    && current
                        .fresh_for
                        .is_some_and(|duration| !duration.is_zero()))
                    || now < state.eligible
                {
                    return current;
                }
                let identity = auth.identity;
                let clock = self.inner.clock.clone();
                let (cancel, mut cancelled) = watch::channel(false);
                let work = async move {
                    let operation = async {
                        let result = fetch(auth.credentials).await;
                        let received = clock.now();
                        let wall = clock.wall_time();
                        let verified = resolve().await;
                        // Tokio timeouts poll an already-ready future first.
                        // Recheck the absolute budget even when completion and
                        // deadline become runnable in the same scheduler turn.
                        if clock.now() >= deadline {
                            return Completion::Unverified(QuotaError::new(QuotaErrorKind::Timeout));
                        }
                        match verified {
                            Ok(auth) => Completion::Verified { identity: auth.identity, result, received, wall },
                            Err(error) => Completion::Unverified(error),
                        }
                    };
                    tokio::select! {
                        biased;
                        _ = cancelled.changed() => Completion::Cancelled,
                        result = tokio::time::timeout_at(deadline, operation) => result.unwrap_or_else(|_|
                            Completion::Unverified(QuotaError::new(QuotaErrorKind::Timeout))),
                    }
                }.boxed().shared();
                state.serial += 1;
                state.flight = Some(Flight {
                    id: state.serial,
                    epoch: state.epoch,
                    waiters: 0,
                    cancel,
                    future: work,
                });
                // The state identity is the epoch's authority; the source's
                // re-resolved identity will be checked before publishing.
                debug_assert!(state.identity.as_ref() == Some(&identity));
            }
            let flight = state.flight.as_mut().unwrap();
            flight.waiters += 1;
            (
                flight.future.clone(),
                Waiter {
                    inner: self.inner.clone(),
                    id: flight.id,
                    epoch: flight.epoch,
                },
            )
        };
        let completion = future.await;
        let mut state = self.inner.state.lock().unwrap();
        if state.epoch != guard.epoch {
            return unavailable(QuotaErrorKind::AuthenticationRequired);
        }
        if state
            .flight
            .as_ref()
            .is_some_and(|flight| flight.id == guard.id && flight.epoch == state.epoch)
        {
            state.flight.take();
            let now = self.inner.clock.now();
            state.eligible = now + MIN_INTERVAL;
            match completion {
                Completion::Verified {
                    identity,
                    result,
                    received,
                    wall,
                } => {
                    if state.identity.as_ref() != Some(&identity) {
                        invalidate(&mut state);
                        state.identity = Some(identity);
                        state.status = QuotaStatus::Unavailable(QuotaError::new(
                            QuotaErrorKind::AuthenticationRequired,
                        ));
                    } else {
                        apply(
                            &mut state,
                            result,
                            received,
                            wall,
                            self.inner.clock.as_ref(),
                        );
                    }
                }
                Completion::Unverified(error) => {
                    // This flight is already complete and removed. Clear auth
                    // proof/data without advancing its epoch, so every joined
                    // waiter receives the same terminal category. A subsequent
                    // identity resolution advances the epoch before reuse.
                    state.identity = None;
                    state.observation = None;
                    state.status = QuotaStatus::Unavailable(error.clone());
                    backoff(&mut state, &error, self.inner.clock.as_ref());
                }
                Completion::Cancelled => {}
            }
        }
        report(&mut state, self.inner.clock.as_ref())
    }

    /// Readers currently joined to the in-flight source read; zero without one.
    /// A reader joins only after resolving identity, which can wait on provider
    /// authentication locks, so a consumer test must observe the join rather
    /// than assume one poll of its reader reaches it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn joined_readers(&self) -> usize {
        let state = self.inner.state.lock().unwrap();
        state.flight.as_ref().map_or(0, |flight| flight.waiters)
    }

    /// Terminal retirement/shutdown, not a user refresh. Releases observations,
    /// cancels owned source work, and wakes every outstanding reader.
    pub fn close(&self) {
        let mut state = self.inner.state.lock().unwrap();
        state.closed = true;
        self.inner.closed.send_replace(true);
        invalidate(&mut state);
        state.status = QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::NoData));
    }
}
fn unavailable(kind: QuotaErrorKind) -> QuotaReport {
    QuotaReport::unavailable(QuotaError::new(kind))
}
fn invalidate<I>(state: &mut State<I>) {
    state.epoch += 1;
    state.identity = None;
    state.observation = None;
    if let Some(flight) = state.flight.take() {
        let _ = flight.cancel.send(true);
    }
}
fn apply<I>(
    state: &mut State<I>,
    result: QuotaFetch,
    received: Instant,
    wall: SystemTime,
    clock: &dyn QuotaClock,
) {
    match result {
        QuotaFetch::Success(meters) => {
            let snapshot = QuotaSnapshot {
                observed_at: wall,
                meters,
            };
            if snapshot.validate().is_err() {
                apply(
                    state,
                    QuotaFetch::Failed(QuotaError::new(QuotaErrorKind::InvalidResponse)),
                    received,
                    wall,
                    clock,
                );
                return;
            }
            let fresh_until = snapshot
                .meters
                .iter()
                .fold(received + TTL, |deadline, meter| {
                    meter.resets_at.map_or(deadline, |reset| {
                        let remaining = reset.duration_since(wall).unwrap_or_default().min(TTL);
                        deadline.min(received + remaining)
                    })
                });
            state.observation = Some(Observation {
                snapshot,
                received,
                fresh_until,
            });
            state.status = QuotaStatus::Ready;
            state.failures = 0;
        }
        QuotaFetch::Unavailable(error) => {
            state.observation = None;
            state.status = QuotaStatus::Unavailable(error.clone());
            backoff(state, &error, clock);
        }
        QuotaFetch::Failed(error) => {
            if matches!(
                error.kind,
                QuotaErrorKind::AuthenticationRequired | QuotaErrorKind::PermissionDenied
            ) {
                state.observation = None;
                state.status = QuotaStatus::Unavailable(error.clone());
            } else {
                state.status = QuotaStatus::Failed(error.clone());
            }
            backoff(state, &error, clock);
        }
    }
}
fn backoff<I>(state: &mut State<I>, error: &QuotaError, clock: &dyn QuotaClock) {
    state.failures = state.failures.saturating_add(1);
    let delay = Duration::from_secs(5 * (1_u64 << state.failures.saturating_sub(1).min(6)))
        .min(MAX_BACKOFF);
    let advice = error
        .retry_at
        .and_then(|time| time.duration_since(clock.wall_time()).ok())
        .unwrap_or_default()
        .min(MAX_BACKOFF);
    state.eligible = clock.now() + delay.max(advice).max(MIN_INTERVAL);
}
fn report<I>(state: &mut State<I>, clock: &dyn QuotaClock) -> QuotaReport {
    let now = clock.now();
    let wall = clock.wall_time();
    if let Some(observation) = state.observation.as_mut() {
        for meter in &observation.snapshot.meters {
            if let Some(reset) = meter.resets_at {
                let remaining = reset.duration_since(wall).unwrap_or_default().min(TTL);
                observation.fresh_until = observation.fresh_until.min(now + remaining);
            }
        }
        QuotaReport {
            snapshot: Some(observation.snapshot.clone()),
            status: state.status.clone(),
            age: Some(now.saturating_duration_since(observation.received)),
            fresh_for: Some(if matches!(state.status, QuotaStatus::Ready) {
                observation.fresh_until.saturating_duration_since(now)
            } else {
                Duration::ZERO
            }),
        }
    } else {
        QuotaReport {
            snapshot: None,
            status: state.status.clone(),
            age: None,
            fresh_for: None,
        }
    }
}
struct Waiter<I> {
    inner: Arc<Inner<I>>,
    id: u64,
    epoch: u64,
}
impl<I> Drop for Waiter<I> {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap();
        if let Some(flight) = state.flight.as_mut().filter(|flight| flight.id == self.id) {
            flight.waiters -= 1;
            if flight.waiters == 0 {
                if let Some(flight) = state.flight.take() {
                    let _ = flight.cancel.send(true);
                }
                state.eligible = self.inner.clock.now() + MIN_INTERVAL;
            }
        }
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
