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
    inbox: Inbox,
    tasks: Tasks,
}

impl Batch {
    pub(crate) fn new(count: usize, inbox: Inbox, tasks: Tasks) -> Self {
        Self {
            remaining: Arc::new(AtomicUsize::new(count)),
            admitted: watch::channel(false).0,
            inbox,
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
            supervised: _,
            future,
            mode,
            started,
            maps,
            yield_after,
        } = work;
        let mut yield_for_input = false;
        let (tasks, id, owned, maps, collection) = match mode {
            WaitMode::Coordinate {
                background,
                interactive,
                ending,
                handoff,
            } => {
                let work = async move { apply_maps(future.await, maps).await };
                let id = self
                    .tasks
                    .spawn_coordinator(name, args, work, started, ending, handoff);
                if background {
                    self.arrived();
                    return self.tasks.promote(id);
                }
                yield_for_input = interactive;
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
            (None, None) if yield_for_input => {
                tokio::select! {
                    biased;
                    done = tasks.wait_result(id) => done,
                    _ = self.inbox.wait_for_human() => {
                        // The operation (including its continuation) keeps its
                        // identity. Only its foreground observation ends here.
                        cancellation.armed = false;
                        waiting.preparing();
                        return tasks.promote_with_reason(id, "human input arrived; work continues in the background");
                    }
                }
            }
            (None, None) => tasks.wait_result(id).await,
            (None, Some(after)) => {
                let remaining = after.saturating_sub(started.elapsed());
                tokio::select! {
                    done = tasks.wait_result(id) => done,
                    _ = tokio::time::sleep(remaining) => {
                        // Not finished (running, or still queued for a slot):
                        // hand it to the background rather than stop it, and
                        // tell the model so.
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
        // Work still queued never started: every foreground slot was busy.
        let reason = if object.get("status").and_then(|s| s.as_str()) == Some("queued") {
            format!(
                "not started after {}s because every foreground execution slot was busy, so it was moved to the background, where it starts when a background slot is free",
                after.as_secs()
            )
        } else {
            format!(
                "still running after {}s, so it was moved to the background rather than stopped",
                after.as_secs()
            )
        };
        object.insert("reason".into(), reason.into());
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
