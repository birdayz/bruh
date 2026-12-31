use crate::inbox::Inbox;
use crate::scheduling::Batch;
use crate::task::{State, Tasks};
use crate::tool::{Done, ToolOut};
use futures_util::FutureExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;

fn setup(count: usize) -> (Inbox, Tasks, Batch) {
    let inbox = Inbox::new();
    let tasks = Tasks::with_inbox(inbox.clone());
    let batch = Batch::new(count, inbox.clone(), tasks.clone());
    (inbox, tasks, batch)
}

fn feedback(inbox: &Inbox, text: &str) {
    inbox.push_plugin(crate::plugin::PluginInput {
        origin: Some(crate::item::MessageOrigin::Agent),
        ..crate::plugin::PluginInput::new(text, Vec::new())
    });
}

fn receipt(tasks: &Tasks, done: &Done, reason: &str) -> u64 {
    assert!(!done.is_error, "{}", done.text);
    let value: serde_json::Value = serde_json::from_str(&done.text).unwrap();
    assert_eq!(value["reason"], reason);
    tasks
        .parse_public_id(value["future_id"].as_str().unwrap())
        .unwrap()
}

async fn finished(tasks: &Tasks, id: u64) {
    let mut changes = tasks.subscribe_changes();
    tokio::time::timeout(Duration::from_secs(2), async {
        while tasks.state(id) != Some(State::Finished) {
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("operation failed to finish");
}

struct Dropped(Option<oneshot::Sender<()>>);
impl Drop for Dropped {
    fn drop(&mut self) {
        let _ = self.0.take().unwrap().send(());
    }
}

#[tokio::test]
async fn queued_feedback_keeps_parallel_foreground_work_attached_until_both_finish() {
    let (inbox, tasks, batch) = setup(2);
    feedback(&inbox, "already waiting before tool admission");
    let count = Arc::new(AtomicUsize::new(0));
    let work = |wait: oneshot::Receiver<()>| {
        let count = count.clone();
        ToolOut::foreground(async move {
            count.fetch_add(1, Ordering::SeqCst);
            wait.await.unwrap();
            Done::ok("finished")
        })
    };
    let (a_tx, a_rx) = oneshot::channel();
    let (b_tx, b_rx) = oneshot::channel();
    let waiting = async {
        tokio::join!(
            batch.resolve("a", "{}", work(a_rx)),
            batch.resolve("b", "{}", work(b_rx)),
        )
    };
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());
    assert!(tasks.list().is_empty());
    a_tx.send(()).unwrap();
    finished(&tasks, 1).await;
    assert!(waiting.as_mut().now_or_never().is_none());
    feedback(&inbox, "A finished but B is still foreground");
    assert!(waiting.as_mut().now_or_never().is_none());
    b_tx.send(()).unwrap();
    let (a, b) = waiting.await;
    assert_eq!(a.text, "finished");
    assert_eq!(b.text, "finished");
    assert!(!a.is_error && !b.is_error);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert_eq!(inbox.drain().len(), 2);
    assert!(!tasks.activity().has_work());
}

#[tokio::test]
async fn human_input_never_releases_foreground_or_collection_waits() {
    for mode in ["foreground", "collect"] {
        for already_queued in [false, true] {
            let (inbox, tasks, batch) = setup(1);
            let (release, work) = oneshot::channel();
            let work = async move {
                work.await.unwrap();
                Done::ok("completed once")
            };
            let out = match mode {
                "foreground" => ToolOut::foreground(work),
                "collect" => {
                    let id = tasks.spawn("work", "{}", work);
                    ToolOut::collect(tasks.clone(), id, None)
                }
                _ => unreachable!(),
            };
            if already_queued {
                inbox.push_user("first human message");
            }
            let waiting = batch.resolve(mode, "{}", out);
            tokio::pin!(waiting);
            assert!(waiting.as_mut().now_or_never().is_none(), "{mode}");
            if !already_queued {
                inbox.push_user("first human message");
            }
            inbox.push_plugin(crate::plugin::PluginInput::new(
                "prepared human message",
                Vec::new(),
            ));
            inbox.push_user("second human message");
            assert!(waiting.as_mut().now_or_never().is_none(), "{mode}");
            assert_eq!(
                inbox.pending_users(),
                [
                    "first human message",
                    "prepared human message",
                    "second human message"
                ]
            );
            release.send(()).unwrap();
            let done = waiting.await;
            assert!(!done.is_error);
            assert_eq!(done.text, "completed once", "{mode}");
            assert_eq!(
                inbox
                    .drain()
                    .iter()
                    .filter(|entry| !matches!(entry, crate::inbox::Entry::TaskFinished(_)))
                    .count(),
                3
            );
            assert!(!tasks.activity().has_work());
        }
    }
}

#[tokio::test]
async fn a_ready_observed_marker_never_releases_another_parallel_collector() {
    let (inbox, tasks, batch) = setup(2);
    let a = tasks.spawn("a", "{}", async { Done::ok("ready A") });
    let (release, wait) = oneshot::channel();
    let b = tasks.spawn("b", "{}", async {
        wait.await.unwrap();
        Done::ok("ready B")
    });
    finished(&tasks, a).await;
    let b_wait = batch.resolve(
        "tasks",
        "collect B",
        ToolOut::collect(tasks.clone(), b, None),
    );
    tokio::pin!(b_wait);
    assert!(b_wait.as_mut().now_or_never().is_none());
    let a_out = batch
        .resolve(
            "tasks",
            "collect A",
            ToolOut::collect(tasks.clone(), a, None),
        )
        .await;
    assert_eq!(a_out.text, "ready A");
    assert!(b_wait.as_mut().now_or_never().is_none());
    inbox.push_user("human input beside stale A marker");
    assert!(b_wait.as_mut().now_or_never().is_none());
    feedback(&inbox, "actual feedback beside stale A marker");
    assert!(b_wait.as_mut().now_or_never().is_none());
    assert_eq!(tasks.list().len(), 2, "collect spawned a wrapper task");
    release.send(()).unwrap();
    assert_eq!(b_wait.await.text, "ready B");
    assert!(!tasks.notification_eligible(a));
    assert!(!tasks.notification_eligible(b));
}

#[tokio::test]
async fn unrelated_completion_and_stale_markers_never_release_collection() {
    let (inbox, tasks, batch) = setup(1);
    let (release, work) = oneshot::channel();
    let a = tasks.spawn("a", "{}", async move {
        work.await.unwrap();
        Done::ok("A")
    });
    let waiting = batch.resolve(
        "tasks",
        "collect A",
        ToolOut::collect(tasks.clone(), a, None),
    );
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());
    let delivery = inbox.delivery();
    assert_eq!(delivery.waits.len(), 1);
    assert_eq!(delivery.waits[0].kind, crate::delivery::WaitKind::Observer);
    assert_eq!(delivery.waits[0].operation_id, Some(a));
    let b = tasks.spawn("b", "{}", async { Done::ok("B") });
    finished(&tasks, b).await;
    assert!(waiting.as_mut().now_or_never().is_none());
    assert_eq!(tasks.wait_result(b).await.text, "B");
    assert!(waiting.as_mut().now_or_never().is_none());
    feedback(&inbox, "feedback beside a stale completion marker");
    assert!(waiting.as_mut().now_or_never().is_none());
    assert_eq!(tasks.list().len(), 2, "collect spawned a wrapper task");
    release.send(()).unwrap();
    assert_eq!(waiting.await.text, "A");
    assert!(!tasks.notification_eligible(a));
    assert!(!tasks.notification_eligible(b));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stress_feedback_completion_and_registration_races_preserve_one_result() {
    for round in 0..512 {
        let (inbox, tasks, batch) = setup(1);
        let activity = tasks.activity();
        let executions = Arc::new(AtomicUsize::new(0));
        let count = executions.clone();
        let (release, work) = oneshot::channel();
        let observer = tokio::spawn(async move {
            batch
                .resolve(
                    "work",
                    "{}",
                    ToolOut::foreground(async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        work.await.unwrap();
                        Done::ok("one result")
                    }),
                )
                .await
        });
        let start = Arc::new(tokio::sync::Barrier::new(3));
        let input = {
            let start = start.clone();
            let inbox = inbox.clone();
            tokio::spawn(async move {
                start.wait().await;
                for _ in 0..round % 7 {
                    tokio::task::yield_now().await;
                }
                feedback(&inbox, "usable input");
            })
        };
        let completion = {
            let start = start.clone();
            tokio::spawn(async move {
                start.wait().await;
                for _ in 0..(round / 7) % 7 {
                    tokio::task::yield_now().await;
                }
                release.send(()).unwrap();
            })
        };
        start.wait().await;
        let out = tokio::time::timeout(Duration::from_secs(5), observer)
            .await
            .unwrap_or_else(|_| panic!("lost wake in round {round}"))
            .unwrap();
        input.await.unwrap();
        completion.await.unwrap();
        assert_eq!(out.text, "one result", "round {round}");
        assert!(tasks.wait_result(1).await.is_error, "collected twice");
        assert!(!out.is_error, "round {round}: {out:?}");
        assert_eq!(executions.load(Ordering::SeqCst), 1, "round {round}");
        assert!(!activity.has_work(), "lost an outcome in round {round}");
        assert!(!inbox.is_empty());
        let drained = inbox.drain();
        assert_eq!(
            drained
                .iter()
                .filter(|entry| matches!(entry, crate::inbox::Entry::Plugin { .. }))
                .count(),
            1,
            "input lost or duplicated in round {round}"
        );
        assert_eq!(drained.len(), 1, "foreground completion queued a marker");
        assert!(inbox.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stress_cancellation_racing_explicit_background_admission_never_orphans_work() {
    for round in 0..512 {
        let (inbox, tasks, batch) = setup(1);
        let activity = tasks.activity();
        let (drop_tx, drop_rx) = oneshot::channel();
        let guard = Dropped(Some(drop_tx));
        let observer = tokio::spawn(async move {
            batch
                .resolve(
                    "work",
                    "{}",
                    ToolOut::deferred(async move {
                        let _guard = guard;
                        std::future::pending().await
                    }),
                )
                .await
        });
        let abort = observer.abort_handle();
        let start = Arc::new(tokio::sync::Barrier::new(3));
        let input = {
            let start = start.clone();
            tokio::spawn(async move {
                start.wait().await;
                for _ in 0..round % 7 {
                    tokio::task::yield_now().await;
                }
                feedback(&inbox, "queued while cancellation races");
            })
        };
        let cancel = {
            let start = start.clone();
            tokio::spawn(async move {
                start.wait().await;
                for _ in 0..(round / 7) % 7 {
                    tokio::task::yield_now().await;
                }
                abort.abort();
            })
        };
        start.wait().await;
        match tokio::time::timeout(Duration::from_secs(5), observer)
            .await
            .unwrap()
        {
            Ok(out) => {
                receipt(&tasks, &out, "background");
            }
            Err(error) => assert!(error.is_cancelled(), "round {round}: {error}"),
        }
        input.await.unwrap();
        cancel.await.unwrap();
        // Background admission won: inspectable, manager-owned work. Cancellation won:
        // no hidden entry remains. Either way the last owner reaps the work.
        assert_eq!(
            activity.has_work(),
            !tasks.list().is_empty(),
            "round {round}"
        );
        drop(tasks);
        tokio::time::timeout(Duration::from_secs(5), drop_rx)
            .await
            .unwrap_or_else(|_| panic!("orphaned work in round {round}"))
            .unwrap();
        assert!(!activity.has_work());
    }
}

#[tokio::test(start_paused = true)]
async fn timed_collection_leaves_original_work_and_completion_notice_intact() {
    let (inbox, tasks, batch) = setup(1);
    let (release, work) = oneshot::channel();
    let id = tasks.spawn("build", "{}", async move {
        work.await.unwrap();
        Done::json(serde_json::json!({"built": true}))
    });
    let public_id = tasks.public_id(id);
    let budget = Duration::from_secs(30);
    let mut observer = Box::pin(batch.resolve(
        "tasks",
        "{}",
        ToolOut::collect(tasks.clone(), id, Some(budget)),
    ));
    assert!(observer.as_mut().now_or_never().is_none());
    feedback(&inbox, "does not end observation");
    assert!(observer.as_mut().now_or_never().is_none());
    tokio::time::advance(budget).await;
    let pending = observer.await;
    assert!(!pending.is_error);
    assert_eq!(pending.output_kind, crate::tool::OutputKind::Json);
    let body: serde_json::Value = serde_json::from_str(&pending.text).unwrap();
    let pending = pending.code_value(true).unwrap();
    assert_eq!(pending, body);
    assert_eq!(pending["id"], public_id);
    assert_eq!(pending["ready"], false);
    assert!(pending.get("future_id").is_none());
    assert!(matches!(
        pending["state"].as_str(),
        Some("queued" | "running")
    ));
    assert_eq!(tasks.entries().len(), 1);
    assert!(matches!(
        tasks.state(id),
        Some(State::Queued | State::Running)
    ));

    release.send(()).unwrap();
    finished(&tasks, id).await;
    let notice = tasks.take_notification(id).unwrap();
    assert_eq!(notice.id, public_id);
    assert_eq!(notice.state, State::Finished);
    let done = Batch::new(1, inbox, tasks.clone())
        .resolve("tasks", "{}", ToolOut::collect(tasks, id, Some(budget)))
        .await;
    assert_eq!(
        done.code_value(true).unwrap(),
        serde_json::json!({"built": true})
    );
}

#[tokio::test]
async fn collection_keeps_result_transformations_with_queued_input() {
    let (inbox, tasks, batch) = setup(1);
    let id = tasks.spawn("a", "{}", async { Done::ok("original") });
    finished(&tasks, id).await;
    feedback(&inbox, "note");
    let ToolOut::Deferred(work) = ToolOut::collect(tasks.clone(), id, None) else {
        unreachable!()
    };
    let out = batch
        .resolve(
            "tasks",
            "{}",
            ToolOut::Deferred(work.map(|mut done| async {
                done.text.push_str(" mapped");
                done
            })),
        )
        .await;
    assert_eq!(out.text, "original mapped");
    assert!(out.elapsed.is_some());
    assert!(!tasks.notification_eligible(id));
    assert!(!inbox.is_empty());
}

#[tokio::test]
async fn cancellation_drops_foreground_work_but_not_a_collected_task() {
    let (_, tasks, batch) = setup(1);
    let (drop_tx, drop_rx) = oneshot::channel();
    let guard = Dropped(Some(drop_tx));
    let mut waiting = Box::pin(batch.resolve(
        "a",
        "{}",
        ToolOut::foreground(async move {
            let _guard = guard;
            std::future::pending().await
        }),
    ));
    assert!(waiting.as_mut().now_or_never().is_none());
    drop(waiting);
    assert_eq!(tasks.state(1), None, "cancelled hidden work was retained");
    tokio::time::timeout(Duration::from_secs(2), drop_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tasks.running(), 0);
    let id = tasks.spawn("independent", "{}", std::future::pending());
    let other = Batch::new(1, Inbox::new(), tasks.clone());
    let mut waiting =
        Box::pin(other.resolve("tasks", "{}", ToolOut::collect(tasks.clone(), id, None)));
    assert!(waiting.as_mut().now_or_never().is_none());
    drop(waiting);
    assert!(matches!(
        tasks.state(id),
        Some(State::Queued | State::Running)
    ));
    tasks.cancel(id);
}

#[tokio::test]
async fn background_work_survives_its_batch_but_not_its_last_runtime_owner() {
    let (inbox, tasks, batch) = setup(1);
    feedback(&inbox, "handoff");
    let (drop_tx, drop_rx) = oneshot::channel();
    let guard = Dropped(Some(drop_tx));
    let out = batch
        .resolve(
            "a",
            "{}",
            ToolOut::deferred(async move {
                let _guard = guard;
                std::future::pending().await
            }),
        )
        .await;
    let id = receipt(&tasks, &out, "background");
    drop(batch);
    assert!(matches!(
        tasks.state(id),
        Some(State::Queued | State::Running)
    ));
    drop(tasks);
    tokio::time::timeout(Duration::from_secs(2), drop_rx)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn accepted_and_withdrawn_controls_never_release_foreground_work() {
    let (inbox, tasks, batch) = setup(1);
    inbox.control_applied("owner".into(), true);
    inbox.control_applied("owner".into(), false);
    let (release, work) = oneshot::channel();
    let waiting = batch.resolve(
        "a",
        "{}",
        ToolOut::foreground(async move {
            work.await.unwrap();
            Done::ok("finished")
        }),
    );
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());
    inbox.control_applied("owner".into(), true);
    assert!(waiting.as_mut().now_or_never().is_none());
    assert!(tasks.list().is_empty());
    assert!(inbox.drain().is_empty(), "control fabricated a message");
    assert!(inbox.has_control_work());
    release.send(()).unwrap();
    assert_eq!(waiting.await.text, "finished");
    assert!(inbox.has_control_work());
}

#[tokio::test]
async fn a_failed_receipt_commit_keeps_owned_work_inspectable() {
    use crate::session::{SessionRecord, SessionWriter};
    use crate::tool::{Async, Concurrency, Tool, ToolCtx, ToolDef};
    struct RejectResults;
    impl SessionWriter for RejectResults {
        fn path(&self) -> &std::path::Path {
            std::path::Path::new("in-memory")
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> anyhow::Result<()> {
            if records
                .iter()
                .any(|r| matches!(r, SessionRecord::Item(crate::Item::ToolResult { .. })))
            {
                anyhow::bail!("receipt commit rejected");
            }
            Ok(())
        }
        fn sync(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }
    struct FeedbackWork(Inbox);
    #[async_trait::async_trait]
    impl Tool for FeedbackWork {
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            feedback(&self.0, "input needing attention");
            ToolOut::deferred(std::future::pending())
        }
    }
    let script = serde_json::from_value(serde_json::json!({"steps": [{"calls": [{
        "id": "work", "name": "work", "args": "{}"
    }]}]}))
    .unwrap();
    let registry = crate::Registry::new();
    let mut agent = crate::Agent::new(
        Arc::new(crate::mock::Mock::new(script)),
        registry.clone(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_session(Box::new(RejectResults));
    registry
        .register(
            Arc::new(FeedbackWork(agent.inbox())),
            ToolDef {
                name: "work".into(),
                description: "test".into(),
                parameters: serde_json::json!({"type": "object"}),
                asyncness: Async::Sometimes,
                concurrency: Concurrency::Parallel,
            },
        )
        .unwrap();
    let (tx, mut rx) = crate::event::channel();
    let error = agent.run("start", &tx).await.unwrap_err();
    assert!(format!("{error:#}").contains("receipt commit rejected"));
    assert_eq!(agent.tasks().list().len(), 1);
    assert_eq!(agent.tasks().running(), 1);
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, crate::Event::Item(crate::Item::ToolResult { .. }))),
        "uncommitted receipt advertised as durable input"
    );
    agent.tasks().abort_all();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_background_bash_preserves_execution_and_reaps_its_process_tree() {
    use crate::tool::{Tool, ToolCtx};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::unix::pipe::OpenOptions;

    fn fifo(path: &std::path::Path) {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    async fn stopped(pid: i32) {
        // A killed descendant can briefly remain a zombie awaiting init's
        // reap; it must not keep executing or hold the process group's pipes.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let stat = tokio::fs::read_to_string(format!("/proc/{pid}/stat")).await;
                if stat
                    .as_ref()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                    || stat.as_ref().is_ok_and(|s| {
                        s.rsplit_once(") ")
                            .is_some_and(|(_, fields)| fields.starts_with('Z'))
                    })
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("owned process kept running after cancellation");
    }

    for finish in ["collect", "cancel", "owner-drop"] {
        let dir = tempfile::tempdir().unwrap();
        fifo(&dir.path().join("started"));
        fifo(&dir.path().join("release"));
        let mut started = BufReader::new(
            OpenOptions::new()
                .read_write(true)
                .open_receiver(dir.path().join("started"))
                .unwrap(),
        );
        let mut release = OpenOptions::new()
            .read_write(true)
            .open_sender(dir.path().join("release"))
            .unwrap();
        let (inbox, tasks, batch) = setup(1);
        let mut ctx = ToolCtx {
            cwd: dir.path().into(),
        };
        let out = crate::tools::Bash::default().run(serde_json::json!({
            "command": "printf x >> executions; bash -c 'IFS= read -r value < release; printf \"%s:%s\" \"$PWD\" \"$value\"' & child=$!; printf '%s %s\\n' \"$$\" \"$child\" > started; wait \"$child\"",
            "timeout_ms": 60000,
            "background": true
        }), &ctx).await;
        let observer = tokio::spawn(async move { batch.resolve("bash", "{}", out).await });
        let mut pids = String::new();
        tokio::time::timeout(Duration::from_secs(5), started.read_line(&mut pids))
            .await
            .unwrap()
            .unwrap();
        let pids: Vec<i32> = pids
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        // The owned future must retain the admitted cwd, not this changed one.
        ctx.cwd = std::env::temp_dir();
        feedback(&inbox, "respond before this process exits");
        let out = tokio::time::timeout(Duration::from_secs(5), observer)
            .await
            .unwrap()
            .unwrap();
        let id = receipt(&tasks, &out, "background");
        for pid in &pids {
            assert!(*pid > 1);
            assert_eq!(
                unsafe { libc::kill(*pid, 0) },
                0,
                "handoff killed owned work"
            );
        }
        match finish {
            "collect" => {
                release.write_all(b"released\n").await.unwrap();
                let done = tokio::time::timeout(Duration::from_secs(5), tasks.wait_result(id))
                    .await
                    .unwrap();
                assert!(!done.is_error, "{done:?}");
                assert_eq!(done.text, format!("{}:released", dir.path().display()));
                assert_eq!(std::fs::read(dir.path().join("executions")).unwrap(), b"x");
            }
            "cancel" => {
                assert!(tasks.cancel(id));
            }
            "owner-drop" => {
                drop(tasks);
            }
            _ => unreachable!(),
        }
        for pid in pids {
            stopped(pid).await;
        }
    }
}

#[tokio::test]
async fn foreground_work_outliving_its_wait_moves_to_the_background_without_stopping() {
    let (_inbox, tasks, batch) = setup(1);
    let (finish_tx, finish_rx) = oneshot::channel::<()>();
    let out = batch
        .resolve(
            "bash",
            "{}",
            ToolOut::foreground_yielding(
                async move {
                    finish_rx.await.unwrap();
                    Done::ok("built")
                },
                Duration::from_millis(50),
            ),
        )
        .await;
    let value: serde_json::Value = serde_json::from_str(&out.text).unwrap();
    assert!(
        value["reason"]
            .as_str()
            .unwrap()
            .contains("moved to the background"),
        "{}",
        out.text
    );
    let id = tasks
        .parse_public_id(value["future_id"].as_str().unwrap())
        .unwrap();
    // The call returned, and dropping its batch did not stop the work.
    drop(batch);
    assert!(matches!(
        tasks.state(id),
        Some(State::Queued | State::Running)
    ));
    finish_tx.send(()).unwrap();
    finished(&tasks, id).await;
    assert_eq!(tasks.collect_now(id).text, "built");
}

#[tokio::test]
async fn human_handoff_respects_the_next_input_slice() {
    for by_bytes in [false, true] {
        let inbox = Inbox::new();
        if by_bytes {
            feedback(&inbox, &"x".repeat(crate::inbox::MAX_DRAIN_BYTES));
        } else {
            for _ in 0..crate::inbox::MAX_DRAIN_ENTRIES {
                feedback(&inbox, "feedback");
            }
        }
        inbox.push_user("question");
        let ready = inbox.wait_for_human();
        tokio::pin!(ready);
        assert!(ready.as_mut().now_or_never().is_none());
        assert!(!inbox.drain().is_empty());
        assert!(ready.now_or_never().is_some());
        assert_eq!(inbox.pending_users(), ["question"]);
    }
}

#[tokio::test(start_paused = true)]
async fn timed_handoff_keeps_the_same_coordinator_and_its_deadline() {
    let (inbox, tasks, batch) = setup(1);
    let (handoff, handed_off) = tokio::sync::watch::channel(false);
    let started = tokio::time::Instant::now();
    let out = ToolOut::coordinate(
        started,
        false,
        true,
        Some(Duration::from_secs(30)),
        None,
        handoff,
        async move {
            tokio::time::sleep_until(started + Duration::from_secs(90)).await;
            Done::err("deadline reached")
        },
    );
    let mut waiting = Box::pin(batch.resolve("script", "{}", out));
    assert!(waiting.as_mut().now_or_never().is_none());
    feedback(&inbox, "not a handoff");
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(waiting.as_mut().now_or_never().is_none());
    assert!(!*handed_off.borrow());
    let done = waiting.await;
    assert_eq!(started.elapsed(), Duration::from_secs(30));
    assert!(*handed_off.borrow());
    let body: serde_json::Value = serde_json::from_str(&done.text).unwrap();
    assert!(body["reason"].as_str().unwrap().contains("30s"));
    let id = tasks
        .parse_public_id(body["future_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(tasks.entries().len(), 1);
    let result = tasks.wait_result(id).await;
    assert_eq!(started.elapsed(), Duration::from_secs(90));
    assert!(result.is_error);
    assert_eq!(result.text, "deadline reached");
}

#[tokio::test]
async fn only_eligible_human_input_hands_off_before_the_timer() {
    for mode in ["queued", "new", "prepared", "blocked", "inline"] {
        let (inbox, tasks, batch) = setup(1);
        let (finish_tx, finish_rx) = oneshot::channel::<()>();
        let (handoff, handed_off) = tokio::sync::watch::channel(false);
        let out = ToolOut::coordinate(
            tokio::time::Instant::now(),
            false,
            mode != "inline",
            (mode != "inline").then_some(Duration::from_secs(60)),
            None,
            handoff,
            async move {
                finish_rx.await.unwrap();
                Done::ok("ran")
            },
        );
        if mode == "queued" {
            inbox.push_user("question");
        }
        let waiting = batch.resolve("script", "{}", out);
        tokio::pin!(waiting);
        if mode != "queued" {
            feedback(&inbox, "note");
            assert!(waiting.as_mut().now_or_never().is_none());
            if mode == "blocked" {
                inbox.push_action(crate::action::Action::Effort(None));
            }
            if mode == "prepared" {
                inbox.push_plugin(crate::plugin::PluginInput::new("question", Vec::new()));
            } else {
                inbox.push_user("question");
            }
        }
        if matches!(mode, "blocked" | "inline") {
            assert!(waiting.as_mut().now_or_never().is_none());
            finish_tx.send(()).unwrap();
            assert_eq!(waiting.await.text, "ran");
            assert!(!*handed_off.borrow());
        } else {
            let done = tokio::time::timeout(Duration::from_secs(2), waiting)
                .await
                .unwrap();
            let id = receipt(
                &tasks,
                &done,
                "human input arrived; work continues in the background",
            );
            assert!(*handed_off.borrow());
            assert_eq!(tasks.running(), 1);
            finish_tx.send(()).unwrap();
            finished(&tasks, id).await;
            assert_eq!(tasks.collect_now(id).text, "ran");
        }
        assert!(inbox.pending_users().iter().any(|text| text == "question"));
    }
}

#[tokio::test(start_paused = true)]
async fn an_inline_result_wins_when_human_input_and_the_timer_are_also_ready() {
    let (inbox, tasks, batch) = setup(1);
    let (finish_tx, finish_rx) = oneshot::channel::<()>();
    let (handoff, handed_off) = tokio::sync::watch::channel(false);
    let out = ToolOut::coordinate(
        tokio::time::Instant::now(),
        false,
        true,
        Some(Duration::from_secs(30)),
        None,
        handoff,
        async move {
            finish_rx.await.unwrap();
            Done::ok("ran")
        },
    );
    let waiting = batch.resolve("script", "{}", out);
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());

    finish_tx.send(()).unwrap();
    finished(&tasks, 1).await;
    tokio::time::advance(Duration::from_secs(31)).await;
    inbox.push_user("question");
    assert!(inbox.wait_for_human().now_or_never().is_some());

    assert_eq!(waiting.now_or_never().expect("result is ready").text, "ran");
    assert!(!*handed_off.borrow());
    assert_eq!(inbox.pending_users(), ["question"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_during_result_preparation_releases_a_taken_handoff() {
    use crate::execution::{Ending, Handoffs, Settle};
    use serde_json::Value;
    use std::task::{Context, Poll, Waker};

    struct Recovery(oneshot::Sender<Result<Value, String>>);
    impl Settle for Recovery {
        fn lost(self: Box<Self>, result: Result<Value, String>) {
            let _ = self.0.send(result);
        }
    }

    let (_, tasks, batch) = setup(1);
    let handoffs = Handoffs::new();
    let (recovered, recovery) = oneshot::channel();
    let ticket = handoffs
        .put_settled(
            Box::pin(std::future::ready(Ok(Value::from("exact reply")))),
            Box::new(Recovery(recovered)),
        )
        .ok()
        .unwrap();
    let ToolOut::Deferred(work) = ToolOut::coordinate(
        tokio::time::Instant::now(),
        true,
        false,
        None,
        Some(Ending::new(handoffs.clone())),
        tokio::sync::watch::channel(false).0,
        async move {
            assert_eq!(
                handoffs.poll(ticket, &mut Context::from_waker(Waker::noop())),
                Poll::Ready(Some(Ok(Value::from("exact reply"))))
            );
            Done::ok("exact reply")
        },
    ) else {
        unreachable!()
    };
    let (started, preparing) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let work = work.map(move |done| async move {
        started.send(()).unwrap();
        // Synchronous work inside the final poll cannot be aborted mid-poll.
        blocked.recv_timeout(Duration::from_secs(10)).unwrap();
        done
    });
    let out = batch.resolve("script", "{}", ToolOut::Deferred(work)).await;
    let value: Value = serde_json::from_str(&out.text).unwrap();
    let id = tasks
        .parse_public_id(value["future_id"].as_str().unwrap())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), preparing)
        .await
        .unwrap()
        .unwrap();
    let cancelled = tasks.cancel(id);
    release.send(()).unwrap();
    assert!(cancelled);
    assert_eq!(tasks.state(id), Some(State::Cancelled));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), recovery)
            .await
            .unwrap()
            .unwrap(),
        Ok(Value::from("exact reply"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_coordinator_failure_is_not_collectible_during_reply_fallback() {
    use crate::execution::{Ending, Handoffs, Settle};
    use serde_json::Value;
    use std::task::{Context, Poll, Waker};

    struct Recovery {
        starting: oneshot::Sender<Result<Value, String>>,
        release: std::sync::mpsc::Receiver<()>,
    }
    impl Settle for Recovery {
        fn lost(self: Box<Self>, result: Result<Value, String>) {
            self.starting.send(result).unwrap();
            self.release.recv_timeout(Duration::from_secs(10)).unwrap();
        }
    }

    let (_, tasks, _) = setup(1);
    let handoffs = Handoffs::new();
    let (starting, started) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let ticket = handoffs
        .put_settled(
            Box::pin(std::future::ready(Ok(Value::from("exact reply")))),
            Box::new(Recovery {
                starting,
                release: blocked,
            }),
        )
        .ok()
        .unwrap();
    let ending = Ending::new(handoffs.clone());
    let id = tasks.spawn_coordinator(
        "script",
        "{}",
        async move {
            assert_eq!(
                handoffs.poll(ticket, &mut Context::from_waker(Waker::noop())),
                Poll::Ready(Some(Ok(Value::from("exact reply"))))
            );
            Done::err("failed after taking reply")
        },
        tokio::time::Instant::now(),
        Some(ending),
        tokio::sync::watch::channel(false).0,
    );
    tasks.promote(id);
    let reply = tokio::time::timeout(Duration::from_secs(10), started)
        .await
        .unwrap()
        .unwrap();
    let state_during_fallback = tasks.state(id);
    let early = tasks.collect_now(id);
    release.send(()).unwrap();
    assert_eq!(reply, Ok(Value::from("exact reply")));
    assert_eq!(state_during_fallback, Some(State::Running));
    assert!(
        !early.text.contains("failed after taking reply"),
        "{}",
        early.text
    );
    let result = tokio::time::timeout(Duration::from_secs(10), tasks.wait_result(id))
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.text, "failed after taking reply");
}

#[tokio::test]
async fn panicking_reply_fallback_fails_the_task_instead_of_stranding_waiters() {
    use crate::execution::{Ending, Handoffs, Settle};
    use serde_json::Value;
    use std::task::{Context, Waker};

    struct Recovery;
    impl Settle for Recovery {
        fn lost(self: Box<Self>, _: Result<Value, String>) {
            panic!("handoff fallback panicked");
        }
    }
    struct Record(oneshot::Sender<Result<Value, String>>);
    impl Settle for Record {
        fn lost(self: Box<Self>, value: Result<Value, String>) {
            self.0.send(value).unwrap();
        }
    }

    let (_, tasks, _) = setup(1);
    let handoffs = Handoffs::new();
    let ticket = handoffs
        .put_settled(
            Box::pin(std::future::ready(Ok(Value::from("reply")))),
            Box::new(Recovery),
        )
        .ok()
        .unwrap();
    let (record, recovered) = oneshot::channel();
    let second = handoffs
        .put_settled(
            Box::pin(std::future::ready(Ok(Value::from("second reply")))),
            Box::new(Record(record)),
        )
        .ok()
        .unwrap();
    let ending = Ending::new(handoffs.clone());
    let id = tasks.spawn_coordinator(
        "script",
        "{}",
        async move {
            let mut cx = Context::from_waker(Waker::noop());
            assert!(handoffs.poll(ticket, &mut cx).is_ready());
            assert!(handoffs.poll(second, &mut cx).is_ready());
            handoffs.close_for_result();
            Done::err("failed after taking reply")
        },
        tokio::time::Instant::now(),
        Some(ending),
        tokio::sync::watch::channel(false).0,
    );
    let result = tokio::time::timeout(Duration::from_secs(2), tasks.wait_result(id))
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(
        result.text.contains("handoff fallback panicked"),
        "{}",
        result.text
    );
    assert_eq!(recovered.await.unwrap(), Ok(Value::from("second reply")));
}

#[tokio::test]
async fn a_coordinator_with_its_own_deadline_is_waited_for() {
    let (_inbox, _tasks, batch) = setup(1);
    let out = batch
        .resolve(
            "script",
            "{}",
            ToolOut::coordinate(
                tokio::time::Instant::now(),
                false,
                true,
                None,
                None,
                tokio::sync::watch::channel(false).0,
                async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Done::ok("waited")
                },
            ),
        )
        .await;
    assert_eq!(out.text, "waited");
}

#[tokio::test]
async fn foreground_work_finishing_within_its_wait_answers_inline() {
    let (_inbox, _tasks, batch) = setup(1);
    let out = batch
        .resolve(
            "bash",
            "{}",
            ToolOut::foreground_yielding(async { Done::ok("quick") }, Duration::from_secs(5)),
        )
        .await;
    assert_eq!(out.text, "quick");
}

/// Issue #101: foreground work handed off after its foreground wait gives its
/// foreground permit back. A full set of never-ending handed-off calls (servers,
/// watchers) must not keep a later foreground call from starting.
#[tokio::test]
async fn handed_off_foreground_work_does_not_starve_later_foreground_calls() {
    let inbox = Inbox::new();
    let tasks = Tasks::with_inbox(inbox.clone());
    for _ in 0..crate::task::MAX_RUNNING {
        let batch = Batch::new(1, inbox.clone(), tasks.clone());
        let out = batch
            .resolve(
                "bash",
                "{}",
                ToolOut::foreground_yielding(
                    futures_util::future::pending::<Done>(),
                    Duration::from_millis(20),
                ),
            )
            .await;
        let value: serde_json::Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(value["status"], "running", "{}", out.text);
        assert!(
            value["reason"].as_str().unwrap().contains("still running"),
            "{}",
            out.text
        );
    }
    let batch = Batch::new(1, inbox.clone(), tasks.clone());
    let out = tokio::time::timeout(
        Duration::from_secs(2),
        batch.resolve("bash", "{}", ToolOut::foreground(async { Done::ok("ran") })),
    )
    .await
    .expect("handed-off work starved a later foreground call");
    assert_eq!(out.text, "ran");
}

/// A call that never started (every foreground slot busy) is not "still
/// running": its receipt says so, and handed off it waits for a background
/// permit rather than a foreground one.
#[tokio::test]
async fn a_never_started_call_is_not_reported_as_still_running() {
    let inbox = Inbox::new();
    let tasks = Tasks::with_inbox(inbox.clone());
    let running = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let mut blockers = Vec::new();
    for _ in 0..crate::task::MAX_RUNNING {
        let batch = Batch::new(1, inbox.clone(), tasks.clone());
        let running = running.clone();
        let release = release.clone();
        blockers.push(tokio::spawn(async move {
            batch
                .resolve(
                    "bash",
                    "{}",
                    ToolOut::foreground(async move {
                        running.fetch_add(1, Ordering::SeqCst);
                        release.acquire().await.unwrap().forget();
                        Done::ok("held")
                    }),
                )
                .await
        }));
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while running.load(Ordering::SeqCst) < crate::task::MAX_RUNNING {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let batch = Batch::new(1, inbox.clone(), tasks.clone());
    let out = batch
        .resolve(
            "bash",
            "{}",
            ToolOut::foreground_yielding(async { Done::ok("late") }, Duration::from_millis(20)),
        )
        .await;
    let value: serde_json::Value = serde_json::from_str(&out.text).unwrap();
    assert_eq!(value["status"], "queued", "{}", out.text);
    let reason = value["reason"].as_str().unwrap();
    assert!(reason.contains("not started"), "{}", out.text);
    assert!(!reason.contains("still running"), "{}", out.text);
    let id = tasks
        .parse_public_id(value["future_id"].as_str().unwrap())
        .unwrap();
    // It runs in the background pool while every foreground slot stays busy.
    finished(&tasks, id).await;
    assert_eq!(tasks.collect_now(id).text, "late");
    assert_eq!(running.load(Ordering::SeqCst), crate::task::MAX_RUNNING);
    release.add_permits(crate::task::MAX_RUNNING);
    for blocker in blockers {
        assert_eq!(blocker.await.unwrap().text, "held");
    }
}
