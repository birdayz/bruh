//! Values a nested operation hands to the execution that called it, to be
//! awaited outside the call.
//!
//! An operation such as `agents.ask` has an effect (a request queued) and a
//! value that comes much later (the answer). The call settles once the effect
//! has; the value is handed over here and the coordinator takes it on its own
//! terms, only while its execution is still running. Taking a value, finishing
//! the execution and cancelling it are serialized by one lock, so a value is
//! either taken by the live execution or dropped with the table — never both,
//! never neither. What dropping means is the value's own business: an agent's
//! `Answer` goes to its requester's inbox.
//!
//! The table also holds what the execution owns until it ends: a [`Release`]
//! is released when the execution finishes and dropped when it is cancelled.
//!
//! A value may come with a [`Settle`]: once the value is taken, the execution's
//! whole execution must succeed to make the take final. On failure, limit or
//! cancellation ([`Settle::lost`]), the value goes where it would have gone
//! had nothing taken it, even when logs or an error already show it.

use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

/// A value still to come.
pub type Handoff = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;

/// Something an execution owns until it ends.
pub trait Release: Send {
    /// The execution finished — returned, failed or hit a limit — rather than
    /// being cancelled: let go. Dropping without this means it was cancelled.
    fn release(self: Box<Self>);
}

/// Fallback for a ready value that the execution cannot keep.
pub trait Settle: Send {
    /// A reply observed provisionally by this result, to acknowledge only in
    /// the same journal batch as the successful result itself.
    fn durable_reply_key(&self) -> Option<String> {
        None
    }

    /// Invoked after an unsuccessful provisional take, or immediately from
    /// polling a ready value that overflowed the budget (never observed).
    fn lost(self: Box<Self>, value: Result<Value, String>);
}

const MAX_TAKEN: usize = 128;
const MAX_TAKEN_BYTES: usize = 1024 * 1024;
const LIMIT_ERROR: &str = "provisional answer limit exceeded (128 replies or 1 MiB)";

tokio::task_local! {
    static CURRENT: Option<Handoffs>;
}

/// One execution's handed-over values and holds. Cheap to clone; every clone
/// is the same table.
#[derive(Clone, Default)]
pub struct Handoffs(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    next: u64,
    values: BTreeMap<u64, Handoff>,
    holds: Vec<Box<dyn Release>>,
    /// What decides a value once it is taken, by ticket, until it is.
    settles: BTreeMap<u64, Box<dyn Settle>>,
    /// Taken values whose execution's end decides them, with what was taken.
    taken: Vec<(Box<dyn Settle>, Result<Value, String>)>,
    taken_bytes: usize,
    limit_hit: bool,
    /// Tickets whose value is remembered when taken, for the execution to
    /// present (an awaited message's answer): what it came to, bounded, once
    /// taken.
    watched: BTreeMap<u64, Option<crate::tool::MessageOutcome>>,
    /// Finished or cancelled: nothing more is taken or accepted.
    ended: bool,
}

impl Handoffs {
    pub fn new() -> Self {
        Self::default()
    }

    /// The table of the execution whose nested call is running in this task,
    /// if it has one. A task-local, entered by core around a nested call.
    pub fn current() -> Option<Handoffs> {
        CURRENT.try_with(Option::clone).ok().flatten()
    }

    /// Run `fut` with `handoffs` as its [`Handoffs::current`].
    pub fn enter<F: Future>(handoffs: Option<Handoffs>, fut: F) -> impl Future<Output = F::Output> {
        CURRENT.scope(handoffs, fut)
    }

    /// Hand `value` to the execution; returns its ticket. Once the execution
    /// has ended the value is given back, for the caller to dispose of.
    pub fn put(&self, value: Handoff) -> Result<u64, Handoff> {
        self.insert(value, None).map_err(|(value, _)| value)
    }

    /// Hand `value` to the execution with what decides it once taken
    /// ([`Settle`]). Once the execution has ended both are given back.
    pub fn put_settled(
        &self,
        value: Handoff,
        settle: Box<dyn Settle>,
    ) -> Result<u64, (Handoff, Box<dyn Settle>)> {
        self.insert(value, Some(settle))
            .map_err(|(value, settle)| (value, settle.expect("settlement supplied")))
    }

    fn insert(
        &self,
        value: Handoff,
        settle: Option<Box<dyn Settle>>,
    ) -> Result<u64, (Handoff, Option<Box<dyn Settle>>)> {
        let mut state = self.0.lock().unwrap();
        if state.ended {
            return Err((value, settle));
        }
        state.next += 1;
        let ticket = state.next;
        state.values.insert(ticket, value);
        if let Some(settle) = settle {
            state.settles.insert(ticket, settle);
        }
        Ok(ticket)
    }

    /// Own `hold` until the execution ends. Once it has, the hold is given back.
    pub fn hold(&self, hold: Box<dyn Release>) -> Result<(), Box<dyn Release>> {
        let mut state = self.0.lock().unwrap();
        if state.ended {
            return Err(hold);
        }
        state.holds.push(hold);
        Ok(())
    }

    /// Poll the value behind `ticket`; a ready value is taken. `Ready(None)`
    /// when there is no such value, the execution has ended, or a take exceeded
    /// the provisional budget (see [`Self::limit_error`]). The poll runs
    /// under the table's lock, so it is ordered against [`Self::finish`] and
    /// [`Self::cancel`].
    pub fn poll(&self, ticket: u64, cx: &mut Context<'_>) -> Poll<Option<Result<Value, String>>> {
        let mut state = self.0.lock().unwrap();
        if state.ended || state.limit_hit {
            return Poll::Ready(None);
        }
        let Some(value) = state.values.get_mut(&ticket) else {
            return Poll::Ready(None);
        };
        match value.as_mut().poll(cx) {
            Poll::Ready(result) => {
                state.values.remove(&ticket);
                if let Some(settle) = state.settles.remove(&ticket) {
                    let bytes = match &result {
                        Ok(Value::String(text)) | Err(text) => text.len(),
                        Ok(value) => value.to_string().len(),
                    };
                    if state.taken.len() >= MAX_TAKEN
                        || state.taken_bytes.saturating_add(bytes) > MAX_TAKEN_BYTES
                    {
                        state.limit_hit = true;
                        drop(state);
                        settle.lost(result);
                        return Poll::Ready(None);
                    }
                    state.taken_bytes += bytes;
                    state.taken.push((settle, result.clone()));
                }
                if let Some(seen) = state.watched.get_mut(&ticket) {
                    *seen = Some(crate::tool::MessageOutcome::of(&result));
                }
                Poll::Ready(Some(result))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    /// A provisional answer exceeded this execution's retained reply budget.
    /// The coordinator must fail, even if guest code could catch an await error.
    pub fn limit_error(&self) -> Option<&'static str> {
        self.0.lock().unwrap().limit_hit.then_some(LIMIT_ERROR)
    }

    /// Remember what `ticket`'s value comes to when it is taken.
    pub fn watch(&self, ticket: u64) {
        self.0.lock().unwrap().watched.entry(ticket).or_insert(None);
    }

    /// Forget `ticket`'s value, taken or not.
    pub fn unwatch(&self, ticket: u64) {
        self.0.lock().unwrap().watched.remove(&ticket);
    }

    /// What a watched ticket's value came to, if the execution took it. The
    /// watch ends with this, taken or not: a value taken later is not
    /// remembered. Readable after the execution has ended.
    pub fn take_outcome(&self, ticket: u64) -> Option<crate::tool::MessageOutcome> {
        self.0.lock().unwrap().watched.remove(&ticket).flatten()
    }

    pub(crate) fn durable_reply_keys(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .taken
            .iter()
            .filter_map(|(settle, _)| settle.durable_reply_key())
            .collect()
    }

    /// Close the coordinator's table where it returns. Only provisional
    /// replies outlive it, owned by the worker until result admission.
    pub(crate) fn close_for_result(&self) {
        self.end(true).cleanup(false, false);
    }

    /// The execution returned: drop every value not taken, release every
    /// hold, and keep every settled value it took unless the provisional
    /// budget was exceeded. In that case the taken values use their fallback.
    pub fn finish(&self) {
        let ended = self.end(false);
        let recover = ended.limit_hit;
        ended.cleanup(false, recover);
    }

    /// The execution failed or hit a limit: as [`Self::finish`], except that
    /// the settled values it took are lost with it.
    pub fn fail(&self) {
        self.end(false).cleanup(false, true);
    }

    /// The execution was cancelled: drop every value not taken and every
    /// hold; the settled values it took are lost with it.
    pub fn cancel(&self) {
        self.end(false).cleanup(true, true);
    }

    /// Whether the execution has ended.
    pub fn ended(&self) -> bool {
        self.0.lock().unwrap().ended
    }

    /// Mark the end; what it held is dropped by the caller, outside the lock,
    /// since dropping a value may take other locks.
    fn end(&self, preserve_taken: bool) -> Ended {
        let mut state = self.0.lock().unwrap();
        state.ended = true;
        Ended {
            // A value never taken decides itself when it is dropped.
            untaken: std::mem::take(&mut state.settles),
            values: std::mem::take(&mut state.values),
            holds: std::mem::take(&mut state.holds),
            taken: if preserve_taken {
                Vec::new()
            } else {
                std::mem::take(&mut state.taken)
            },
            limit_hit: state.limit_hit,
        }
    }
}

/// What an ended execution held.
struct Ended {
    untaken: BTreeMap<u64, Box<dyn Settle>>,
    values: BTreeMap<u64, Handoff>,
    holds: Vec<Box<dyn Release>>,
    taken: Vec<(Box<dyn Settle>, Result<Value, String>)>,
    limit_hit: bool,
}

impl Ended {
    fn cleanup(self, cancelled: bool, recover: bool) {
        use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

        // Native tools own these callbacks and destructors. One panic cannot
        // skip the remaining replies, and none of this holds the table lock.
        fn attempt(first_panic: &mut Option<Box<dyn std::any::Any + Send>>, action: impl FnOnce()) {
            if let Err(panic) = catch_unwind(AssertUnwindSafe(action))
                && first_panic.is_none()
            {
                *first_panic = Some(panic);
            }
        }
        let mut first_panic = None;
        for value in self.values.into_values() {
            attempt(&mut first_panic, || drop(value));
        }
        for hold in self.holds {
            attempt(&mut first_panic, || {
                if cancelled {
                    drop(hold);
                } else {
                    hold.release();
                }
            });
        }
        for (settle, value) in self.taken {
            attempt(&mut first_panic, || {
                if recover {
                    settle.lost(value);
                } else {
                    drop((settle, value));
                }
            });
        }
        for settle in self.untaken.into_values() {
            attempt(&mut first_panic, || drop(settle));
        }
        if let Some(panic) = first_panic
            && !std::thread::panicking()
        {
            resume_unwind(panic);
        }
    }
}

/// Cancels the table when dropped unless the execution finished first.
pub(crate) struct Ending(Option<Handoffs>);

impl Ending {
    pub(crate) fn new(handoffs: Handoffs) -> Self {
        Self(Some(handoffs))
    }

    /// On failure, recover replies before publication. Keep successful takes
    /// only after the operation manager accepts the result.
    pub(crate) fn finish(mut self, returned: bool) {
        if let Some(handoffs) = self.0.take() {
            if returned {
                handoffs.finish();
            } else {
                handoffs.fail();
            }
        }
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        if let Some(handoffs) = self.0.take() {
            handoffs.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counted(Arc<AtomicUsize>, Arc<AtomicUsize>);
    impl Release for Counted {
        fn release(self: Box<Self>) {
            self.1.fetch_add(1, Ordering::SeqCst);
            std::mem::forget(self);
        }
    }
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counters() -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
        (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)))
    }

    /// Drops when the future is dropped, untaken.
    struct Probe(Arc<AtomicUsize>);
    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn noop() -> Context<'static> {
        Context::from_waker(std::task::Waker::noop())
    }

    #[test]
    fn a_ready_value_is_taken_once_and_an_ended_table_refuses_everything() {
        let handoffs = Handoffs::new();
        let ticket = handoffs
            .put(Box::pin(async { Ok(Value::from("answer")) }))
            .ok()
            .unwrap();
        assert_eq!(
            handoffs.poll(ticket, &mut noop()),
            Poll::Ready(Some(Ok(Value::from("answer"))))
        );
        assert_eq!(handoffs.poll(ticket, &mut noop()), Poll::Ready(None));
        handoffs.finish();
        assert!(handoffs.put(Box::pin(async { Ok(Value::Null) })).is_err());
        let (dropped, released) = counters();
        assert!(
            handoffs
                .hold(Box::new(Counted(dropped.clone(), released.clone())))
                .is_err()
        );
    }

    #[test]
    fn finishing_releases_holds_and_cancelling_drops_them_with_untaken_values() {
        for cancel in [false, true] {
            let handoffs = Handoffs::new();
            let (dropped, released) = counters();
            let untaken = Arc::new(AtomicUsize::new(0));
            let probe = Probe(untaken.clone());
            let ticket = handoffs
                .put(Box::pin(async move {
                    let _probe = probe;
                    std::future::pending::<()>().await;
                    Ok(Value::Null)
                }))
                .ok()
                .unwrap();
            assert_eq!(handoffs.poll(ticket, &mut noop()), Poll::Pending);
            handoffs
                .hold(Box::new(Counted(dropped.clone(), released.clone())))
                .ok()
                .unwrap();
            let ending = Ending::new(handoffs.clone());
            if cancel {
                drop(ending);
            } else {
                ending.finish(true);
            }
            assert!(handoffs.ended());
            assert_eq!(untaken.load(Ordering::SeqCst), 1, "cancel={cancel}");
            assert_eq!(released.load(Ordering::SeqCst), usize::from(!cancel));
            assert_eq!(dropped.load(Ordering::SeqCst), usize::from(cancel));
            assert_eq!(handoffs.poll(ticket, &mut noop()), Poll::Ready(None));
        }
    }

    /// Counts what became of a settled value.
    struct Settled(Arc<Mutex<Vec<Result<Value, String>>>>);
    impl Settle for Settled {
        fn lost(self: Box<Self>, value: Result<Value, String>) {
            self.0.lock().unwrap().push(value);
        }
    }

    #[test]
    fn the_129th_provisional_take_falls_back_with_the_other_128() {
        let handoffs = Handoffs::new();
        let lost = Arc::new(Mutex::new(Vec::new()));
        let answer = Value::from("short answer");
        for _ in 0..128 {
            let ticket = handoffs
                .put_settled(
                    Box::pin(std::future::ready(Ok(answer.clone()))),
                    Box::new(Settled(lost.clone())),
                )
                .ok()
                .unwrap();
            assert_eq!(
                handoffs.poll(ticket, &mut noop()),
                Poll::Ready(Some(Ok(answer.clone())))
            );
        }
        let ticket = handoffs
            .put_settled(
                Box::pin(std::future::ready(Ok(answer.clone()))),
                Box::new(Settled(lost.clone())),
            )
            .ok()
            .unwrap();
        assert_eq!(handoffs.poll(ticket, &mut noop()), Poll::Ready(None));
        assert_eq!(handoffs.limit_error(), Some(LIMIT_ERROR));
        handoffs.fail();
        assert_eq!(*lost.lock().unwrap(), vec![Ok(answer); 129]);
    }

    #[test]
    fn sequential_takes_over_budget_fall_back_without_truncating() {
        let handoffs = Handoffs::new();
        let lost = Arc::new(Mutex::new(Vec::new()));
        let first = "a".repeat(1_048_576);
        let ticket = handoffs
            .put_settled(
                Box::pin(std::future::ready(Ok(Value::from(first.clone())))),
                Box::new(Settled(lost.clone())),
            )
            .ok()
            .unwrap();
        assert_eq!(
            handoffs.poll(ticket, &mut noop()),
            Poll::Ready(Some(Ok(Value::from(first.clone()))))
        );
        let next = handoffs
            .put_settled(
                Box::pin(std::future::ready(Ok(Value::from("b")))),
                Box::new(Settled(lost.clone())),
            )
            .ok()
            .unwrap();
        assert_eq!(handoffs.poll(next, &mut noop()), Poll::Ready(None));
        assert_eq!(handoffs.limit_error(), Some(LIMIT_ERROR));
        handoffs.finish();
        assert_eq!(
            *lost.lock().unwrap(),
            [Ok(Value::from("b")), Ok(Value::from(first))]
        );
    }

    #[test]
    fn cancellation_recovers_taken_replies_even_when_a_hold_panics_on_drop() {
        struct PanickingHold;
        impl Release for PanickingHold {
            fn release(self: Box<Self>) {}
        }
        impl Drop for PanickingHold {
            fn drop(&mut self) {
                panic!("hold drop panicked");
            }
        }

        let handoffs = Handoffs::new();
        let lost = Arc::new(Mutex::new(Vec::new()));
        assert!(handoffs.hold(Box::new(PanickingHold)).is_ok());
        let reply = Ok(Value::from("exact reply"));
        let ticket = handoffs
            .put_settled(
                Box::pin(std::future::ready(reply.clone())),
                Box::new(Settled(lost.clone())),
            )
            .ok()
            .unwrap();
        assert_eq!(
            handoffs.poll(ticket, &mut noop()),
            Poll::Ready(Some(reply.clone()))
        );
        let cancellation =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handoffs.cancel()));
        assert!(cancellation.is_err());
        assert_eq!(*lost.lock().unwrap(), [reply]);
    }

    #[test]
    fn a_taken_settled_value_is_kept_on_return_and_lost_on_failure_or_cancel() {
        for end in ["finish", "fail", "cancel"] {
            let handoffs = Handoffs::new();
            let lost = Arc::new(Mutex::new(Vec::new()));
            let settled = || Box::new(Settled(lost.clone()));
            let taken = handoffs
                .put_settled(Box::pin(async { Ok(Value::from("answer")) }), settled())
                .ok()
                .unwrap();
            let untaken = handoffs
                .put_settled(
                    Box::pin(std::future::pending::<Result<Value, String>>()),
                    settled(),
                )
                .ok()
                .unwrap();
            assert!(handoffs.poll(taken, &mut noop()).is_ready());
            assert!(handoffs.poll(untaken, &mut noop()).is_pending());
            match end {
                "finish" => handoffs.finish(),
                "fail" => handoffs.fail(),
                _ => handoffs.cancel(),
            }
            // A value never taken decides itself; only the taken one is settled.
            let expected = if end == "finish" {
                Vec::new()
            } else {
                vec![Ok(Value::from("answer"))]
            };
            assert_eq!(*lost.lock().unwrap(), expected, "{end}");
            assert!(
                handoffs
                    .put_settled(Box::pin(async { Ok(Value::Null) }), settled())
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn the_current_table_is_only_inside_its_scope() {
        assert!(Handoffs::current().is_none());
        let handoffs = Handoffs::new();
        let seen = Handoffs::enter(Some(handoffs.clone()), async {
            Handoffs::current().is_some()
        })
        .await;
        assert!(seen);
        assert!(Handoffs::current().is_none());
    }
}
