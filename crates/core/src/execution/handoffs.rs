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
        let mut state = self.0.lock().unwrap();
        if state.ended {
            return Err(value);
        }
        state.next += 1;
        let ticket = state.next;
        state.values.insert(ticket, value);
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
    /// when there is no such value or the execution has ended. The poll runs
    /// under the table's lock, so it is ordered against [`Self::finish`] and
    /// [`Self::cancel`].
    pub fn poll(&self, ticket: u64, cx: &mut Context<'_>) -> Poll<Option<Result<Value, String>>> {
        let mut state = self.0.lock().unwrap();
        if state.ended {
            return Poll::Ready(None);
        }
        let Some(value) = state.values.get_mut(&ticket) else {
            return Poll::Ready(None);
        };
        match value.as_mut().poll(cx) {
            Poll::Ready(result) => {
                state.values.remove(&ticket);
                if let Some(seen) = state.watched.get_mut(&ticket) {
                    *seen = Some(crate::tool::MessageOutcome::of(&result));
                }
                Poll::Ready(Some(result))
            }
            Poll::Pending => Poll::Pending,
        }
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

    /// The execution finished: drop every value not taken and release every hold.
    pub fn finish(&self) {
        let (values, holds) = self.end();
        drop(values);
        for hold in holds {
            hold.release();
        }
    }

    /// The execution was cancelled: drop every value not taken and every hold.
    pub fn cancel(&self) {
        drop(self.end());
    }

    /// Whether the execution has ended.
    pub fn ended(&self) -> bool {
        self.0.lock().unwrap().ended
    }

    /// Mark the end; what it held is dropped by the caller, outside the lock,
    /// since dropping a value may take other locks.
    fn end(&self) -> (BTreeMap<u64, Handoff>, Vec<Box<dyn Release>>) {
        let mut state = self.0.lock().unwrap();
        state.ended = true;
        (
            std::mem::take(&mut state.values),
            std::mem::take(&mut state.holds),
        )
    }
}

/// Cancels the table when dropped unless the execution finished first.
pub(crate) struct Ending(Option<Handoffs>);

impl Ending {
    pub(crate) fn new(handoffs: Handoffs) -> Self {
        Self(Some(handoffs))
    }

    pub(crate) fn finish(mut self) {
        if let Some(handoffs) = self.0.take() {
            handoffs.finish();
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
                ending.finish();
            }
            assert!(handoffs.ended());
            assert_eq!(untaken.load(Ordering::SeqCst), 1, "cancel={cancel}");
            assert_eq!(released.load(Ordering::SeqCst), usize::from(!cancel));
            assert_eq!(dropped.load(Ordering::SeqCst), usize::from(cancel));
            assert_eq!(handoffs.poll(ticket, &mut noop()), Poll::Ready(None));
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
