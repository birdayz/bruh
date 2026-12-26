//! An agent's own loop, for a frontend to be a client of.
//!
//! The agent waits for its inbox, runs a turn for whatever is queued, and
//! waits again. A frontend puts input in the inbox, asks a turn to stop, and
//! reads [`News`]; it never holds the agent. So nothing a frontend shows — a
//! panel, a sign-in, another agent's view, a closed browser tab — decides
//! whether the agent runs.

use crate::Agent;
use crate::diagnostics::diagnostic_error;
use crate::event::{self, Event};
use crate::item::{Cost, Item};
use crate::state::Phase;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

/// What the loop tells its frontend, in order.
#[derive(Debug)]
pub enum News {
    /// Queued input woke it; this is turn `n`.
    Started(u64),
    Event(Event),
    Ended(Ended),
    /// The turn finished cleanly with an accepted session switch; the inbox
    /// is sealed until the session owner completes the switch or unseals it.
    Switch(crate::switching::SwitchRequest),
}

/// How a turn ended: definitive state, after every event it emitted.
#[derive(Debug)]
pub struct Ended {
    pub error: Option<String>,
    /// The calls a stopped turn left without results, now answered.
    pub interrupted: Option<Vec<Item>>,
    pub phase: Phase,
    pub cost: Cost,
}

/// The frontend's side of the loop.
pub struct Root {
    pub news: mpsc::UnboundedReceiver<News>,
    stop: Stopper,
    /// Set before the handle drops: the loop suspends a running turn for the
    /// next executor instead of stopping it (RFC 0035).
    suspend: Arc<std::sync::atomic::AtomicBool>,
    /// Dropped, it ends the loop: a running turn is stopped first.
    _shutdown: watch::Sender<()>,
}

/// Stops turns; cheap to clone, for whoever else may need to.
#[derive(Clone)]
pub struct Stopper {
    turn: Arc<watch::Sender<u64>>,
    maintenance: Arc<watch::Sender<u64>>,
}

impl Stopper {
    /// Stop turn `n` if it is still running. Naming the turn keeps a late
    /// request from stopping the next one.
    pub fn stop(&self, turn: u64) {
        self.turn.send_if_modified(|stopped| {
            let newer = turn > *stopped;
            *stopped = (*stopped).max(turn);
            newer
        });
        self.cancel_maintenance();
    }

    /// Cancel idle auxiliary work without inventing a conversational turn ID.
    pub fn cancel_maintenance(&self) {
        self.maintenance
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }
}

impl Root {
    pub fn stop(&self, turn: u64) {
        self.stop.stop(turn);
    }

    /// End the loop for a host shutdown (RFC 0035). Unlike dropping the
    /// handle, a running turn is not stopped: it is suspended, its journal
    /// still says it is running, and whoever opens the journal next continues
    /// it. Only `Suspended` is recorded on the way out, so the next resume is
    /// a hand-off, not a crash attempt.
    pub fn suspend(self) {
        self.suspend
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// A shared switch that suspends instead of stopping when the handle
    /// drops, for owners that drop the handle elsewhere.
    pub fn suspender(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.suspend.clone()
    }

    pub fn cancel_maintenance(&self) {
        self.stop.cancel_maintenance();
    }

    pub fn stopper(&self) -> Stopper {
        self.stop.clone()
    }
}

impl Root {
    /// A handle whose news the caller writes: for testing a frontend
    /// without an agent.
    pub fn scripted() -> (Self, mpsc::UnboundedSender<News>) {
        let (news_tx, news) = mpsc::unbounded_channel();
        let (stop, _) = watch::channel(0);
        let (maintenance, _) = watch::channel(0);
        let (shutdown, _) = watch::channel(());
        let root = Root {
            news,
            stop: Stopper {
                turn: Arc::new(stop),
                maintenance: Arc::new(maintenance),
            },
            suspend: Default::default(),
            _shutdown: shutdown,
        };
        (root, news_tx)
    }
}

/// The other side of a [`Root`] whose loop runs elsewhere — another process,
/// say. Whoever holds it writes the loop's news and carries the frontend's
/// stops to wherever the loop is.
pub struct Elsewhere {
    pub news: mpsc::UnboundedSender<News>,
    /// The highest turn the frontend asked to stop.
    pub stop: watch::Receiver<u64>,
    /// Bumped each time the frontend cancels idle maintenance.
    pub maintenance: watch::Receiver<u64>,
    /// Closes when the frontend drops its handle.
    pub dropped: watch::Receiver<()>,
}

impl Root {
    /// A handle for a loop that is not in this process. Nothing here runs a
    /// turn: the returned [`Elsewhere`] relays both ways.
    pub fn elsewhere() -> (Self, Elsewhere) {
        let (news_tx, news) = mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(0);
        let (maintenance, maintenance_rx) = watch::channel(0);
        let (shutdown, shutdown_rx) = watch::channel(());
        let root = Root {
            news,
            stop: Stopper {
                turn: Arc::new(stop),
                maintenance: Arc::new(maintenance),
            },
            suspend: Default::default(),
            _shutdown: shutdown,
        };
        let elsewhere = Elsewhere {
            news: news_tx,
            stop: stop_rx,
            maintenance: maintenance_rx,
            dropped: shutdown_rx,
        };
        (root, elsewhere)
    }
}

/// The loop for `agent` and the handle a frontend drives it with. The loop is
/// a future borrowing the agent, to be polled alongside the frontend; it ends
/// when the handle is dropped.
pub fn start(agent: &mut Agent) -> (Root, impl Future<Output = ()> + '_) {
    let (news_tx, news) = mpsc::unbounded_channel();
    let (stop, stop_rx) = watch::channel(0);
    let (maintenance, maintenance_rx) = watch::channel(0);
    let (shutdown, shutdown_rx) = watch::channel(());
    let root = Root {
        news,
        stop: Stopper {
            turn: Arc::new(stop),
            maintenance: Arc::new(maintenance),
        },
        suspend: Default::default(),
        _shutdown: shutdown,
    };
    let suspend = root.suspend.clone();
    (
        root,
        drive(
            agent,
            news_tx,
            stop_rx,
            maintenance_rx,
            shutdown_rx,
            suspend,
        ),
    )
}

/// [`start`], owning the agent: the loop can be spawned, and gives the agent
/// back when the handle is dropped and any running turn has been stopped.
pub fn start_owned(mut agent: Agent) -> (Root, impl Future<Output = Agent> + Send + 'static) {
    let (news_tx, news) = mpsc::unbounded_channel();
    let (stop, stop_rx) = watch::channel(0);
    let (maintenance, maintenance_rx) = watch::channel(0);
    let (shutdown, shutdown_rx) = watch::channel(());
    let root = Root {
        news,
        stop: Stopper {
            turn: Arc::new(stop),
            maintenance: Arc::new(maintenance),
        },
        suspend: Default::default(),
        _shutdown: shutdown,
    };
    let suspend = root.suspend.clone();
    let run = async move {
        drive(
            &mut agent,
            news_tx,
            stop_rx,
            maintenance_rx,
            shutdown_rx,
            suspend,
        )
        .await;
        agent
    };
    (root, run)
}

async fn drive(
    agent: &mut Agent,
    news: mpsc::UnboundedSender<News>,
    mut stop: watch::Receiver<u64>,
    mut maintenance: watch::Receiver<u64>,
    mut shutdown: watch::Receiver<()>,
    suspend: Arc<std::sync::atomic::AtomicBool>,
) {
    let inbox = agent.inbox();
    let mut turn = 0;
    // Only a producer-side change may retry input a turn could not use.
    // Delivery events and stale notification permits are not new input.
    let mut unchanged = None;
    let mut maintenance_at = None;
    let mut changes = inbox.subscribe_changes();
    loop {
        if shutdown.has_changed().is_err() {
            return;
        }
        if inbox.is_sealed_for_switch() {
            tokio::select! {
                _ = changes.changed() => {},
                closed = shutdown.changed() => if closed.is_err() { return },
            }
            continue;
        }
        let revision = inbox.input_revision();
        let empty = inbox.is_empty();
        // Unlike a model-issued switch, a frontend can request navigation
        // while no turn (and no other input) is waiting. The idle driver is
        // already at the boundary; no synthetic input or turn is necessary.
        if empty && let Some(req) = inbox.take_and_seal_switch() {
            if news.send(News::Switch(req)).is_err() {
                return;
            }
            continue;
        }
        if unchanged == Some(revision) || empty {
            if empty && maintenance_at != Some(revision) {
                maintenance_at = Some(revision);
                if !idle_maintenance(
                    agent,
                    &news,
                    &inbox,
                    &mut changes,
                    &mut maintenance,
                    &mut shutdown,
                )
                .await
                {
                    return;
                }
                continue;
            }
            tokio::select! {
                _ = changes.changed() => {},
                closed = shutdown.changed() => if closed.is_err() { return },
            }
            continue;
        }
        unchanged = None;
        // A cancellation for a previous idle boundary must not reach the
        // maintenance that follows this newly admitted conversational turn.
        let _ = maintenance.borrow_and_update();
        turn += 1;
        if news.send(News::Started(turn)).is_err() {
            return;
        }
        let (tx, mut rx) = event::channel();
        let records = agent.records().len();
        let outcome = {
            let run = agent.run_pending(&tx);
            tokio::pin!(run);
            loop {
                tokio::select! {
                    // Events first: they must all precede the turn's end.
                    biased;
                    Some(ev) = rx.recv() => {
                        let _ = news.send(News::Event(ev));
                    }
                    result = &mut run => break Some(result),
                    _ = stop.wait_for(|stopped| *stopped >= turn) => break None,
                    _ = shutdown.changed() => break None,
                }
            }
        };
        drop(tx);
        while let Ok(ev) = rx.try_recv() {
            let _ = news.send(News::Event(ev));
        }
        let mut terminal = false;
        let (mut error, interrupted) = match outcome {
            Some(Ok(ran)) => {
                if !ran {
                    unchanged = Some(revision);
                }
                (None, None)
            }
            Some(Err(error)) => {
                // A failed provider request may already have accepted a bounded
                // input slice. Its untouched tail is still runnable; only an
                // error with no durable progress needs a new submission.
                if agent.records().len() == records {
                    unchanged = Some(revision);
                }
                let mut error = diagnostic_error(&error);
                let failed = crate::durable::Outcome::Failed {
                    reason: "the turn failed".into(),
                };
                if agent.phase() == Phase::Idle {
                    if let Err(end) = agent.fail_turn("the turn failed") {
                        terminal = true;
                        error
                            .push_str(&format!("\nTurn repair failed: {}", diagnostic_error(&end)));
                    }
                } else {
                    match agent.interrupt_with("the turn failed", failed) {
                        Ok(repairs) => {
                            for item in repairs {
                                let _ = news.send(News::Event(Event::Item(item)));
                            }
                        }
                        Err(repair) => {
                            terminal = true;
                            error.push_str(&format!(
                                "\nTurn repair failed: {}",
                                diagnostic_error(&repair)
                            ));
                        }
                    }
                }
                (Some(error), None)
            }
            // A host shutdown suspends the turn for the next executor: no
            // repair, no end; only `Suspended` is recorded (RFC 0035).
            None if suspend.load(std::sync::atomic::Ordering::SeqCst) => {
                agent.suspend();
                return;
            }
            // The owner closed during preparation, before a turn started.
            // Return the idle agent so close-time repair settles its unread
            // requests; an explicit stop does not follow this path.
            None if shutdown.has_changed().is_err()
                && !agent.is_working()
                && agent.phase() == Phase::Idle => return,
            // Dropping the turn mid tool-run leaves calls without results,
            // which providers reject; the machine answers them.
            None => match agent.interrupt("interrupted by the user") {
                Ok(repairs) => (None, Some(repairs)),
                Err(error) => {
                    terminal = true;
                    (Some(diagnostic_error(&error)), Some(Vec::new()))
                }
            },
        };
        if let Err(readiness) = agent.ensure_ready_for_input() {
            terminal = true;
            error.get_or_insert_with(|| diagnostic_error(&readiness));
        }
        if terminal {
            inbox.recipient().revoke();
            error.get_or_insert_with(String::new).push_str(
                "\nRunner stopped; close and reopen the session before continuing. Pending input has not been retried.",
            );
        }
        let clean_end = error.is_none() && interrupted.is_none() && !terminal;
        if !clean_end && let Some(req) = inbox.cancel_pending_switch() {
            let _ = news.send(News::Event(Event::Notice {
                source: "session".into(),
                message: format!("cancelled switch to {}", req.target.label()),
            }));
        }
        let ended = Ended {
            error,
            interrupted,
            phase: agent.phase(),
            cost: agent.cost(),
        };
        if news.send(News::Ended(ended)).is_err() {
            return;
        }
        if clean_end && let Some(req) = inbox.take_and_seal_switch() {
            if news.send(News::Switch(req)).is_err() {
                return;
            }
            continue;
        }
        if terminal {
            // Ordinary input, stop signals and task notifications cannot repair
            // a poisoned journal. Keep the queue inspectable until the owner
            // ends this runner and explicitly reopens the durable session.
            tokio::select! {
                _ = news.closed() => {},
                _ = shutdown.changed() => {},
            }
            return;
        }
    }
}

/// One auxiliary maintenance operation per idle producer revision. Input and
/// owner cancellation win before another poll of the provider/metadata future.
async fn idle_maintenance(
    agent: &mut Agent,
    news: &mpsc::UnboundedSender<News>,
    inbox: &crate::Inbox,
    changes: &mut watch::Receiver<u64>,
    maintenance: &mut watch::Receiver<u64>,
    shutdown: &mut watch::Receiver<()>,
) -> bool {
    let revision = inbox.input_revision();
    let (tx, mut rx) = event::channel();
    let mut keep_running = true;
    let mut timed_out = false;
    {
        let work = agent.auto_name_if_due(&tx);
        tokio::pin!(work);
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(10));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => { keep_running = false; break },
                _ = news.closed() => { keep_running = false; break },
                _ = maintenance.changed() => break,
                changed = changes.changed() => {
                    if changed.is_err() || inbox.input_revision() != revision || !inbox.is_empty() {
                        break;
                    }
                },
                _ = &mut deadline => { timed_out = true; break },
                Some(event) = rx.recv() => { let _ = news.send(News::Event(event)); },
                result = &mut work => {
                    if let Err(error) = result {
                        let _ = tx.send(Event::Notice {
                            source: "automatic_name".into(),
                            message: diagnostic_error(&error).chars().take(1024).collect(),
                        });
                    }
                    break;
                },
            }
        }
    }
    // Dropping the operation above cancels provider work. Its guard retains any
    // completed usage/cancellation facts; flush them before the next main turn
    // or before returning ownership at shutdown. No conversational repair or
    // phase/turn-end event belongs to this idle operation.
    let terminal = if let Err(error) = agent.settle_automatic_names(&tx) {
        inbox.recipient().revoke();
        let _ = tx.send(Event::Error(format!(
            "{}\nRunner stopped; close and reopen the session before continuing. Pending input has not been retried.",
            diagnostic_error(&error)
        )));
        true
    } else {
        false
    };
    if timed_out {
        let _ = tx.send(Event::Notice {
            source: "automatic_name".into(),
            message: "automatic naming timed out after 10 seconds".into(),
        });
    }
    drop(tx);
    while let Ok(event) = rx.try_recv() {
        let _ = news.send(News::Event(event));
    }
    if terminal && keep_running {
        // Input/Stop cannot repair poisoned persistence. Keep pending input
        // inspectable and yield until the owner closes this runner; do not
        // manufacture a Started/Ended cycle to discover the same failure.
        tokio::select! {
            _ = news.closed() => {},
            _ = shutdown.changed() => {},
        }
        return false;
    }
    keep_running
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    mod automatic_names;
    mod diagnostics;
    mod recovery;

    fn agent(script: &str) -> Agent {
        let provider = crate::mock::Mock::new(serde_json::from_str(script).unwrap());
        Agent::new(
            Arc::new(provider),
            crate::Registry::new(),
            crate::ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
    }

    fn assert_messaging_revoked(inbox: &crate::Inbox) {
        use crate::messaging::{Acceptance, Envelope, Kind, Observer, Outcome};
        struct Rejected;
        impl Observer for Rejected {
            fn accepted(&self, _: Acceptance) {
                panic!("a terminal runner accepted a session message");
            }
            fn finished(&self, _: Outcome) {
                panic!("rejected admission must not retain an observer");
            }
        }
        let recipient = inbox.recipient();
        assert!(recipient.validate().is_err());
        assert!(inbox.sender("root").source().is_err());
        assert!(
            recipient
                .admit(
                    Envelope {
                        request_id: "after-terminal".into(),
                        source: crate::Inbox::new().sender("external").source().unwrap(),
                        kind: Kind::Request,
                        message: "must not queue on a terminal runner".into(),
                    },
                    Arc::new(Rejected),
                )
                .is_err()
        );
    }

    async fn next(root: &mut Root) -> News {
        tokio::time::timeout(Duration::from_secs(5), root.news.recv())
            .await
            .expect("the root said nothing")
            .expect("the root loop ended")
    }

    /// Everything a turn says, up to and including its end.
    async fn turn(root: &mut Root) -> (u64, Vec<Event>, Ended) {
        let News::Started(n) = next(root).await else {
            panic!("a turn starts with Started")
        };
        let mut events = Vec::new();
        loop {
            match next(root).await {
                News::Event(ev) => events.push(ev),
                News::Ended(ended) => return (n, events, ended),
                News::Started(_) => panic!("a turn started inside a turn"),
                News::Switch(_) => {}
            }
        }
    }

    #[tokio::test]
    async fn input_wakes_the_root_on_its_own_and_its_turn_ends_with_its_state() {
        let mut agent = agent(r#"{"steps":[{"text":"one"},{"text":"two"}]}"#);
        let inbox = agent.inbox();
        let (mut root, driver) = start(&mut agent);
        let frontend = async {
            inbox.push_user("first");
            let (n, events, ended) = turn(&mut root).await;
            assert_eq!(n, 1);
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, Event::TextDelta(t) if t == "one"))
            );
            assert!(ended.error.is_none() && ended.interrupted.is_none());
            assert_eq!(ended.phase, Phase::Idle);
            assert_eq!(ended.cost.steps, 1);
            // Nobody asks for a turn: queued input is enough.
            inbox.push_user("second");
            let (n, _, ended) = turn(&mut root).await;
            assert_eq!((n, ended.cost.steps), (2, 2));
            drop(root);
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(frontend, driver)
        })
        .await
        .expect("dropping the handle ends the loop");
        assert_eq!(agent.items().len(), 4);
    }

    #[tokio::test]
    async fn stopping_names_the_turn_and_repairs_it() {
        let mut agent = agent(
            r#"{"steps":[
                {"calls":[{"id":"c1","name":"nope","args":"{}"}], "delay_ms": 60000},
                {"text":"after"}
            ]}"#,
        );
        let inbox = agent.inbox();
        let (mut root, driver) = start(&mut agent);
        let frontend = async {
            inbox.push_user("slow");
            let News::Started(n) = next(&mut root).await else {
                panic!()
            };
            root.stop(n);
            let ended = loop {
                if let News::Ended(ended) = next(&mut root).await {
                    break ended;
                }
            };
            assert!(ended.interrupted.is_some(), "stopped, not finished");
            assert_eq!(ended.phase, Phase::Idle);
            // A stop for a finished turn does not reach the next one.
            root.stop(n);
            inbox.push_user("again");
            let (m, _, ended) = turn(&mut root).await;
            assert_eq!(m, n + 1);
            assert!(ended.interrupted.is_none(), "{:?}", ended.error);
            drop(root);
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(frontend, driver)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dropping_the_handle_mid_turn_stops_it() {
        let mut agent = agent(r#"{"steps":[{"text":"late", "delay_ms": 60000}]}"#);
        let inbox = agent.inbox();
        let (mut root, driver) = start(&mut agent);
        let frontend = async {
            inbox.push_user("slow");
            assert!(matches!(next(&mut root).await, News::Started(1)));
            drop(root);
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(frontend, driver)
        })
        .await
        .expect("the loop ended with its handle");
        assert_eq!(agent.phase(), Phase::Idle, "the turn was interrupted");
    }
}
