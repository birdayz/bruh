//! Batch admission and foreground observation of runtime-owned operations.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::watch;

use crate::inbox::Inbox;
use crate::task::Tasks;
use crate::tool::{Done, Pending, ResultMap, ToolOut, WaitMode};

#[derive(Clone)]
pub(crate) struct Batch {
    remaining: Arc<AtomicUsize>,
    admitted: watch::Sender<bool>,
    #[cfg(test)]
    inbox: Inbox,
    tasks: Tasks,
}

impl Batch {
    pub(crate) fn new(count: usize, _inbox: Inbox, tasks: Tasks) -> Self {
        Self {
            remaining: Arc::new(AtomicUsize::new(count)),
            admitted: watch::channel(false).0,
            #[cfg(test)]
            inbox: _inbox,
            tasks,
        }
    }

    fn arrived(&self) {
        if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.admitted.send_replace(true);
        }
    }

    #[cfg(test)]
    pub(crate) async fn resolve(&self, name: &str, args: &str, out: ToolOut) -> Done {
        let waiting = self.inbox.wait_delivery(Some("test-call"), name);
        self.resolve_observed(name, args, out, waiting).await
    }

    pub(crate) async fn resolve_observed(
        &self,
        name: &str,
        args: &str,
        out: ToolOut,
        waiting: crate::delivery::Waiting,
    ) -> Done {
        let ToolOut::Deferred(work) = out else {
            self.arrived();
            let ToolOut::Done(done) = out else {
                unreachable!()
            };
            return done;
        };
        // Do not move admission metadata into the manager's worker. In
        // particular a Collect mode owns a Tasks handle; retaining one in a
        // managed future would keep its own task table alive indefinitely.
        let Pending {
            future,
            mode,
            started,
            maps,
            yield_after,
        } = work;
        let (tasks, id, owned, maps, collection) = match mode {
            WaitMode::Coordinate { background } => {
                let work = async move { apply_maps(future.await, maps).await };
                let id = self.tasks.spawn_coordinator(name, args, work, started);
                if background {
                    self.arrived();
                    return self.tasks.promote(id);
                }
                (self.tasks.clone(), id, true, Default::default(), None)
            }
            WaitMode::New { background } => {
                let work = async move { apply_maps(future.await, maps).await };
                if background {
                    let id = self.tasks.spawn_with(name, args, work, started);
                    self.arrived();
                    return self.tasks.promote(id);
                }
                let id = self.tasks.spawn_foreground(name, args, work, started);
                (self.tasks.clone(), id, true, Default::default(), None)
            }
            WaitMode::Collect { tasks, id, .. } => (tasks, id, false, maps, Some(future)),
            // A direct poll is the whole of what the call asks: hold it until
            // there is something to say (`tools.tasks.poll_wait`).
            WaitMode::Poll {
                tasks,
                id,
                kind,
                limit: _,
                hold,
            } => {
                drop(future);
                let held = tasks.clone();
                let wait: crate::tool::Work = Box::pin(async move {
                    let start = tokio::time::Instant::now();
                    let why = held.hold_poll(id, start + hold, None).await;
                    held.poll_answer(id, kind, Some((why, start.elapsed())))
                });
                (tasks, id, false, maps, Some(wait))
            }
        };
        waiting.observe(id);
        let mut cancellation = Attached {
            tasks: tasks.clone(),
            id,
            armed: owned,
        };
        let _observer = tasks.observe(id);
        self.arrived();
        let mut admitted = self.admitted.subscribe();
        while !*admitted.borrow_and_update() {
            if admitted.changed().await.is_err() {
                break;
            }
        }

        let done = match (collection, yield_after) {
            (Some(wait), _) => wait.await,
            (None, None) => tasks.wait_result(id).await,
            (None, Some(after)) => {
                let remaining = after.saturating_sub(started.elapsed());
                tokio::select! {
                    done = tasks.wait_result(id) => done,
                    _ = tokio::time::sleep(remaining) => {
                        // Still running: hand it to the background rather than
                        // stop it, and tell the model so.
                        cancellation.armed = false;
                        waiting.preparing();
                        return moved_to_background(tasks.promote(id), after);
                    }
                }
            }
        };
        cancellation.armed = false;
        waiting.preparing();
        apply_maps(done, maps).await
    }
}

/// The receipt of work moved to the background after its foreground wait.
fn moved_to_background(receipt: Done, after: std::time::Duration) -> Done {
    if receipt.is_error {
        return receipt;
    }
    let mut value: serde_json::Value =
        serde_json::from_str(&receipt.text).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "reason".into(),
            format!(
                "still running after {}s, so it was moved to the background rather than stopped",
                after.as_secs()
            )
            .into(),
        );
    }
    Done::ok(value.to_string())
}

pub(crate) async fn apply_maps(
    mut done: Done,
    maps: std::collections::VecDeque<ResultMap>,
) -> Done {
    for map in maps {
        done = map(done).await;
    }
    done
}

/// Cancelling the foreground invocation cancels its owned work.
/// A collector only observes, and therefore never cancels someone else's task.
struct Attached {
    tasks: Tasks,
    id: u64,
    armed: bool,
}

impl Drop for Attached {
    fn drop(&mut self) {
        if self.armed {
            self.tasks.cancel_attached(self.id);
        }
    }
}
