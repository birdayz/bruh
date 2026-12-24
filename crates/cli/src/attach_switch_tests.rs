//! Client-local navigation, exercised through the same generated shared API.

use super::*;
use bruh_tui::link::{AgentTable as _, CommandSource as _, Queue as _};

fn session(id: &str, turn: Option<u64>) -> pb::Snapshot {
    pb::Snapshot {
        session_path: Some(format!("/{id}.jsonl")),
        running_turn: turn,
        inbox: pb::InboxSnapshot {
            generation: 0,
            session_path: format!("/{id}.jsonl"),
            ..Default::default()
        }
        .into(),
        agents: vec![agent(
            bruh_agents::ROOT,
            1,
            &[message(format!("{id} history"))],
            0,
        )],
        ..Default::default()
    }
}

fn created(id: &str) -> Result<pb::CreateConversationResponse, ConnectError> {
    Ok(pb::CreateConversationResponse {
        id: id.into(),
        ..Default::default()
    })
}

/// Acknowledge a recovery and wait for the pump to have finished taking it.
///
/// The pump clears `recovering` only after it is scheduled again, and a switch
/// asked for while it is set is rejected outright. A test that means to switch
/// *after* a recovery has to wait for that, not race it.
async fn acknowledge_and_wait(link: &Link, recovery: bruh_tui::link::Recovery) {
    acknowledge(recovery);
    bounded(async {
        while link.recovering.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

async fn switch(link: Arc<Link>, path: &str) -> tokio::task::JoinHandle<Option<u64>> {
    let path = PathBuf::from(path);
    tokio::spawn(async move {
        let generation = link.snapshot().generation;
        link.push_action_for(generation, Action::Resume(path))
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn rebind_keeps_old_watch_live_then_commits_route_and_waits_for_recovery_before_new_deltas() {
    let (entered, mut entered_rx) = mpsc::unbounded_channel();
    let gate = Arc::new(Semaphore::new(0));
    let (completed, mut completed_rx) = mpsc::unbounded_channel();
    let service = Arc::new(Controlled {
        creates: Mutex::new(VecDeque::from([created("b"), created("a")])),
        page_gate: Some(gate.clone()),
        page_entered: Some(entered),
        stop_completed: Some(completed),
        ..Default::default()
    });
    let a = service.watch_channel();
    a.send(Ok(snapshot_message(session("a", Some(5))))).unwrap();
    let b = service.watch_channel();
    let mut target = session("b", Some(1));
    target.agents[0].transcript_start = 1;
    target.agents[0].transcript_epoch = 7;
    target.commands = pb::CommandCatalog {
        names: vec!["probe".into()],
        ..Default::default()
    }
    .into();
    b.send(Ok(snapshot_message(target))).unwrap();
    b.send(Ok(change_message(
        bruh_agents::ROOT,
        Change::Delta(Box::new(pb::Delta {
            text: "b live".into(),
            ..Default::default()
        })),
    )))
    .unwrap();
    service
        .pages
        .lock()
        .unwrap()
        .push_back(pb::GetTranscriptResponse {
            start: 0,
            entries: vec![message("b earlier")],
            ..Default::default()
        });
    let fixture = controlled(service.clone());
    let stream = open(&fixture.client, "a").await;
    let (link, mut root, elsewhere, mut recoveries) = make_link(fixture.client.clone(), "a");
    let (tasks, _task_rx) = bruh_core::event::channel();
    let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
    let initial = bounded(recoveries.recv()).await.unwrap();
    assert!(initial.switch_from.is_none());
    acknowledge_and_wait(&link, initial).await;
    let old_generation = link.snapshot().generation;

    let switching = switch(link.clone(), "/b.jsonl").await;
    bounded(entered_rx.recv()).await.unwrap();
    a.send(Ok(change_message(
        bruh_agents::ROOT,
        Change::Delta(Box::new(pb::Delta {
            text: "a continues during hydration".into(),
            ..Default::default()
        })),
    )))
    .unwrap();
    assert!(matches!(bounded(root.news.recv()).await.unwrap(),
        News::Event(Event::TextDelta(text)) if text == "a continues during hydration"));
    assert_eq!(link.id(), "a");
    assert_eq!(link.snapshot().generation, old_generation);
    assert!(!switching.is_finished());
    gate.add_permits(1);

    let recovery = bounded(recoveries.recv()).await.unwrap();
    // Acceptance must not await the UI's own Recovery.applied acknowledgement.
    assert_eq!(bounded(switching).await.unwrap(), Some(0));
    assert_eq!(recovery.switch_from.as_deref(), Some(Path::new("/a.jsonl")));
    assert_eq!(recovery.items.len(), 2);
    let b_turn = recovery.running_turn.unwrap();
    assert!(
        b_turn > 5,
        "frontend IDs cannot reuse the target's lower wire turn"
    );
    assert_eq!(link.id(), "b");
    assert_eq!(
        link.snapshot().session_path.as_deref(),
        Some(Path::new("/b.jsonl"))
    );
    let generation = link.snapshot().generation;
    assert!(generation > old_generation);
    assert!(
        root.news.try_recv().is_err(),
        "target deltas overtook Recovery"
    );
    assert!(
        service.stops.lock().unwrap().is_empty(),
        "switching stopped shared work"
    );

    // This old-session signal arrives after commit, while the new projection
    // is waiting for the UI. Neither its turn nor its companion maintenance
    // cancellation may reach B.
    root.stop(5);
    acknowledge(recovery);
    assert!(matches!(bounded(root.news.recv()).await.unwrap(),
        News::Event(Event::TextDelta(text)) if text == "b live"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), completed_rx.recv())
            .await
            .is_err()
    );

    assert_eq!(
        link.push_action_for(old_generation, Action::Name(Some("stale".into()))),
        None
    );
    assert!(service.action_requests.lock().unwrap().is_empty());
    assert_eq!(
        link.push_action_for(generation, Action::Name(Some("current".into()))),
        Some(17)
    );
    link.observe_effort_options(
        &ProviderId::default_instance("test"),
        "m",
        EffortOptions::default(),
    );
    link.push_user("root input".into()).unwrap();
    link.prepare(":probe").unwrap();
    link.tell("worker", "child input").unwrap();
    link.stop("worker").unwrap();
    link.delete("worker").unwrap();
    link.human_input();
    let actions = service.action_requests.lock().unwrap().clone();
    assert_eq!(actions.len(), 3);
    assert!(actions.iter().all(|r| r.conversation_id == "b"));
    assert_eq!(
        actions[0].generation,
        Some(0),
        "local generation leaked onto the shared wire"
    );
    assert!(actions[1].observe_effort_options.as_option().is_some());
    assert!(actions[2].human_input);
    assert!(
        service
            .sends
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.conversation_id == "b")
    );
    assert_eq!(service.deletes.lock().unwrap()[0].conversation_id, "b");
    assert_eq!(bounded(completed_rx.recv()).await.unwrap().agent, "worker");

    root.stop(b_turn);
    let stops = [
        bounded(completed_rx.recv()).await.unwrap(),
        bounded(completed_rx.recv()).await.unwrap(),
    ];
    assert!(stops.iter().all(|r| r.conversation_id == "b"));
    assert!(
        stops.iter().any(|r| r.turn == Some(1)),
        "frontend turn was not translated: {stops:?}"
    );
    assert!(stops.iter().any(|r| r.maintenance_only == Some(true)));

    // Choosing the session shown again reloads it: a fresh Watch of the same
    // conversation, no Create and no navigation.
    let reload = service.watch_channel();
    reload
        .send(Ok(snapshot_message(session("b", Some(1)))))
        .unwrap();
    let reloading = switch(link.clone(), "/b.jsonl").await;
    let recovery = bounded(recoveries.recv()).await.unwrap();
    assert!(recovery.reloaded && recovery.switch_from.is_none());
    acknowledge_and_wait(&link, recovery).await;
    assert_eq!(bounded(reloading).await.unwrap(), Some(0));
    assert_eq!(service.create_requests.lock().unwrap().len(), 1);
    assert_eq!(service.watch_requests.lock().unwrap().len(), 3);

    let again = service.watch_channel();
    again
        .send(Ok(snapshot_message(session("a", Some(1)))))
        .unwrap();
    let switching = switch(link.clone(), "/a.jsonl").await;
    let recovery = bounded(recoveries.recv()).await.unwrap();
    assert_eq!(bounded(switching).await.unwrap(), Some(0));
    assert_eq!(recovery.switch_from.as_deref(), Some(Path::new("/b.jsonl")));
    let next_turn = recovery.running_turn.unwrap();
    assert!(next_turn > b_turn);
    assert!(link.snapshot().generation > generation);
    acknowledge(recovery);
    root.stop(next_turn);
    let stops = [
        bounded(completed_rx.recv()).await.unwrap(),
        bounded(completed_rx.recv()).await.unwrap(),
    ];
    assert!(stops.iter().all(|r| r.conversation_id == "a"));
    assert!(stops.iter().any(|r| r.turn == Some(1)));
    assert_eq!(
        service.create_requests.lock().unwrap()[0].path.as_deref(),
        Some("/b.jsonl")
    );
    drop(root);
    bounded(pumping).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn failed_create_watch_and_hydration_leave_selected_session_and_old_stream_untouched() {
    let service = Arc::new(Controlled {
        creates: Mutex::new(VecDeque::from([
            Err(ConnectError::not_found("missing journal")),
            created("watch-failure"),
            created("invalid-history"),
        ])),
        ..Default::default()
    });
    let a = service.watch_channel();
    a.send(Ok(snapshot_message(session("a", Some(5))))).unwrap();
    let failed_watch = service.watch_channel();
    failed_watch
        .send(Err(ConnectError::unavailable("watch failed")))
        .unwrap();
    let invalid_history = service.watch_channel();
    let mut snapshot = session("invalid-history", Some(1));
    snapshot.agents[0].transcript_start = 3;
    invalid_history
        .send(Ok(snapshot_message(snapshot)))
        .unwrap();
    service
        .pages
        .lock()
        .unwrap()
        .push_back(pb::GetTranscriptResponse {
            start: 3,
            entries: Vec::new(),
            ..Default::default()
        });
    let fixture = controlled(service.clone());
    let stream = open(&fixture.client, "a").await;
    let (link, mut root, elsewhere, mut recoveries) = make_link(fixture.client.clone(), "a");
    let (tasks, _task_rx) = bruh_core::event::channel();
    let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
    acknowledge_and_wait(&link, bounded(recoveries.recv()).await.unwrap()).await;
    for path in [
        "/missing.jsonl",
        "/watch-failure.jsonl",
        "/invalid-history.jsonl",
    ] {
        assert_eq!(
            bounded(switch(link.clone(), path).await).await.unwrap(),
            None
        );
        assert!(matches!(bounded(root.news.recv()).await.unwrap(),
            News::Event(Event::Notice { source, message }) if source == "session" && message.contains("could not open the session")));
        assert_eq!(link.id(), "a");
        assert_eq!(link.snapshot().generation, 0);
        assert_eq!(link.state.lock().unwrap().running_turn, Some(5));
        assert!(recoveries.try_recv().is_err());
        a.send(Ok(marker())).unwrap();
        assert!(
            matches!(bounded(root.news.recv()).await.unwrap(), News::Event(Event::Notice { message, .. }) if message == "after all preceding updates")
        );
    }
    assert!(service.stops.lock().unwrap().is_empty());
    assert!(
        service.action_requests.lock().unwrap().is_empty(),
        "Resume must never reach RunAction"
    );
    drop(root);
    bounded(pumping).await.unwrap();
}

#[tokio::test]
async fn rebind_translates_all_generation_projections_and_keeps_resync_in_the_same_namespace() {
    let fixture = controlled(Arc::new(Controlled::default()));
    let (link, mut root, _elsewhere, mut recoveries) = make_link(fixture.client.clone(), "a");
    let mut initial = session("a", Some(5));
    initial.inbox.as_option_mut().unwrap().generation = 8;
    let ready = link.replace_snapshot(initial).unwrap();
    acknowledge(recoveries.recv().await.unwrap());
    ready.await.unwrap();
    let action = bruh_core::action::PendingAction {
        id: 17,
        generation: 0,
        action: Action::Name(Some("b named".into())),
        running: false,
    };
    let mut target = session("b", Some(1));
    target
        .inbox
        .as_option_mut()
        .unwrap()
        .actions
        .push(proto_conv::pending_action_to_proto(&action));
    target
        .inbox
        .as_option_mut()
        .unwrap()
        .pending
        .push(pb::PendingInputItem {
            kind: Some(pb::__buffa::oneof::pending_input_item::Kind::Action(
                Box::new(proto_conv::pending_action_to_proto(&action)),
            )),
            ..Default::default()
        });
    target.agents[0].delivery = pb::Delivery {
        generation: 0,
        inputs: vec![pb::DeliveryInput {
            generation: 0,
            ..Default::default()
        }],
        ..Default::default()
    }
    .into();
    let ready = link
        .replace_snapshot_for(
            target.clone(),
            Replace::Switch {
                id: "b".into(),
                stopped: 0,
                switched_to: None,
            },
            None,
        )
        .unwrap();
    let recovery = recoveries.recv().await.unwrap();
    let turn = recovery.running_turn;
    acknowledge(recovery);
    ready.await.unwrap();
    let generation = link.snapshot().generation;
    assert_eq!(generation, 9);
    assert_eq!(link.route_for(8), None);
    assert_eq!(link.route_for(generation), Some(("b".into(), 0)));
    assert_eq!(link.snapshot().actions[0].generation, generation);
    assert!(
        matches!(&link.pending()[0], PendingInput::Action(action) if action.generation == generation)
    );
    assert_eq!(
        bruh_tui::link::Queue::delivery(&*link).generation,
        generation
    );
    assert_eq!(
        bruh_tui::link::Queue::delivery(&*link).inputs[0].generation,
        generation
    );
    link.apply_root(pb::AgentUpdate {
        change: Some(Change::Status(Box::new(pb::AgentStatus {
            action_finished: proto_conv::action_finished_to_proto(
                &action,
                &Ok(bruh_core::action::Outcome::Name(Some("b named".into()))),
                Duration::from_millis(10),
            )
            .into(),
            ..Default::default()
        }))),
        ..Default::default()
    });
    assert!(
        matches!(root.news.try_recv().unwrap(), News::Event(Event::ActionFinished { action, .. }) if action.generation == generation)
    );
    let (tasks, _task_rx) = bruh_core::event::channel();
    link.apply(
        pb::WatchResponse {
            update: Some(Update::Title(Box::new(pb::Title {
                title: "b named".into(),
                revision: 2,
                ..Default::default()
            }))),
            ..Default::default()
        },
        &tasks,
    );
    assert!(
        matches!(root.news.try_recv().unwrap(), News::Event(Event::SessionNameChanged { generation: observed, path, .. }) if observed == generation && path == Path::new("/b.jsonl"))
    );
    target.inbox.as_option_mut().unwrap().generation = 2;
    let ready = link.replace_snapshot(target).unwrap();
    let recovery = recoveries.recv().await.unwrap();
    assert!(recovery.switch_from.is_none());
    assert_eq!(recovery.running_turn, turn);
    assert_eq!(link.snapshot().generation, generation + 2);
    assert_eq!(link.route_for(generation + 2), Some(("b".into(), 2)));
    acknowledge(recovery);
    ready.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_preflight_cannot_commit_after_its_old_generation_changes_or_its_watch_is_lost() {
    for lost in [false, true] {
        let (entered, mut entered_rx) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let service = Arc::new(Controlled {
            // The second is the reconnect after a loss reopening "a".
            creates: Mutex::new(VecDeque::from([created("b"), created("a")])),
            page_gate: Some(gate.clone()),
            page_entered: Some(entered),
            ..Default::default()
        });
        let a = service.watch_channel();
        a.send(Ok(snapshot_message(session("a", Some(5))))).unwrap();
        let b = service.watch_channel();
        let mut target = session("b", Some(1));
        target.agents[0].transcript_start = 1;
        b.send(Ok(snapshot_message(target))).unwrap();
        let reconnected = service.watch_channel();
        reconnected
            .send(Ok(snapshot_message(session("a", Some(5)))))
            .unwrap();
        service
            .pages
            .lock()
            .unwrap()
            .push_back(pb::GetTranscriptResponse {
                start: 0,
                entries: vec![message("earlier")],
                ..Default::default()
            });
        let fixture = controlled(service.clone());
        let stream = open(&fixture.client, "a").await;
        let (link, mut root, elsewhere, mut recoveries) = make_link(fixture.client.clone(), "a");
        let (tasks, _task_rx) = bruh_core::event::channel();
        let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
        acknowledge_and_wait(&link, bounded(recoveries.recv()).await.unwrap()).await;
        let switching = switch(link.clone(), "/b.jsonl").await;
        bounded(entered_rx.recv()).await.unwrap();
        if lost {
            let mut connection = bruh_tui::link::Connection::subscribe(&*link);
            a.send(Err(ConnectError::unavailable("old Watch failed")))
                .unwrap();
            bounded(connection.wait_for(|state| !state.is_connected()))
                .await
                .unwrap();
        } else {
            a.send(Ok(pb::WatchResponse {
                update: Some(Update::Inbox(Box::new(pb::InboxSnapshot {
                    generation: 1,
                    ..Default::default()
                }))),
                ..Default::default()
            }))
            .unwrap();
            a.send(Ok(marker())).unwrap();
            assert!(matches!(
                bounded(root.news.recv()).await.unwrap(),
                News::Event(Event::Notice { .. })
            ));
        }
        gate.add_permits(1);
        // Whether it reaches the pump while reconnecting, while the reconnect
        // waits to be shown, or after it on the rebased route, it is refused.
        assert_eq!(bounded(switching).await.unwrap(), None);
        if lost {
            let recovery = bounded(recoveries.recv()).await.unwrap();
            assert!(recovery.reconnected.is_some());
            assert!(recovery.switch_from.is_none());
            acknowledge(recovery);
        }
        assert_eq!(link.id(), "a");
        assert!(recoveries.try_recv().is_err());
        assert!(service.stops.lock().unwrap().is_empty());
        drop(root);
        bounded(pumping).await.unwrap();
    }
}

#[tokio::test]
async fn prepared_switch_drains_old_stop_and_maintenance_before_committing_target() {
    let (completed, mut completed_rx) = mpsc::unbounded_channel();
    let service = Arc::new(Controlled {
        stop_completed: Some(completed),
        ..Default::default()
    });
    let old = service.watch_channel();
    old.send(Ok(snapshot_message(session("a", Some(5)))))
        .unwrap();
    let target = service.watch_channel();
    target
        .send(Ok(snapshot_message(session("b", Some(1)))))
        .unwrap();
    let fixture = controlled(service.clone());
    let (stream, snapshot) = watch_snapshot(&fixture.client, "a").await.unwrap();
    let (target_stream, target_snapshot) = watch_snapshot(&fixture.client, "b").await.unwrap();
    let (link, root, elsewhere, mut recoveries) = make_link(fixture.client.clone(), "a");
    let mut initial = State::from_snapshot(&snapshot).unwrap();
    initial.id = "a".into();
    *link.state.lock().unwrap() = initial;
    let (accepted, ready) = oneshot::channel();
    link.switches
        .send(SwitchRequest {
            reload: false,
            id: "b".into(),
            generation: 0,
            stream: target_stream,
            snapshot: target_snapshot,
            accepted,
        })
        .unwrap_or_else(|_| panic!("switch queue closed"));
    root.stop(5);
    root.cancel_maintenance();
    let (tasks, _task_rx) = bruh_core::event::channel();
    let pumping = tokio::spawn(pump(link, stream, elsewhere, tasks));
    assert!(bounded(ready).await.unwrap());
    let recovery = bounded(recoveries.recv()).await.unwrap();
    let turn = recovery.running_turn.unwrap();
    acknowledge(recovery);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), completed_rx.recv())
            .await
            .is_err()
    );
    root.stop(turn);
    let stops = [
        bounded(completed_rx.recv()).await.unwrap(),
        bounded(completed_rx.recv()).await.unwrap(),
    ];
    assert!(stops.iter().all(|r| r.conversation_id == "b"));
    assert!(stops.iter().any(|r| r.turn == Some(1)));
    drop(root);
    bounded(pumping).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn switch_while_replacement_snapshot_is_unacknowledged_does_not_deadlock() {
    let service = Arc::new(Controlled {
        creates: Mutex::new(VecDeque::from([created("b")])),
        ..Default::default()
    });
    let a = service.watch_channel();
    a.send(Ok(snapshot_message(session("a", Some(5))))).unwrap();
    let fixture = controlled(service.clone());
    let stream = open(&fixture.client, "a").await;
    let (link, mut root, elsewhere, mut recoveries) = make_link(fixture.client.clone(), "a");
    let (tasks, _task_rx) = bruh_core::event::channel();
    let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
    acknowledge(bounded(recoveries.recv()).await.unwrap());

    // A lag replacement snapshot arrives and pump awaits UI acknowledgement.
    a.send(Ok(snapshot_message(session("a", Some(6))))).unwrap();
    let pending = bounded(recoveries.recv()).await.unwrap();
    while !link.recovering.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }

    // Switching before the UI processes the pending Recovery must fail promptly
    // rather than deadlocking the UI thread and pump task.
    let switching = switch(link.clone(), "/b.jsonl").await;
    assert_eq!(bounded(switching).await.unwrap(), None);
    assert_eq!(link.id(), "a");
    assert!(service.create_requests.lock().unwrap().is_empty());

    acknowledge(pending);
    a.send(Ok(marker())).unwrap();
    assert!(matches!(
        bounded(root.news.recv()).await.unwrap(),
        News::Event(Event::Notice { message, .. }) if message == "after all preceding updates"
    ));
    drop(root);
    bounded(pumping).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn switch_preflight_racing_with_lag_snapshot_does_not_deadlock() {
    let (entered, mut entered_rx) = mpsc::unbounded_channel();
    let gate = Arc::new(Semaphore::new(0));
    let service = Arc::new(Controlled {
        creates: Mutex::new(VecDeque::from([created("b")])),
        page_gate: Some(gate.clone()),
        page_entered: Some(entered),
        ..Default::default()
    });
    let a = service.watch_channel();
    a.send(Ok(snapshot_message(session("a", Some(5))))).unwrap();
    let b = service.watch_channel();
    let mut target = session("b", Some(1));
    target.agents[0].transcript_start = 1;
    b.send(Ok(snapshot_message(target))).unwrap();
    service
        .pages
        .lock()
        .unwrap()
        .push_back(pb::GetTranscriptResponse {
            start: 0,
            entries: vec![message("earlier")],
            ..Default::default()
        });
    let fixture = controlled(service.clone());
    let stream = open(&fixture.client, "a").await;
    let (link, mut root, elsewhere, mut recoveries) = make_link(fixture.client.clone(), "a");
    let (tasks, _task_rx) = bruh_core::event::channel();
    let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
    acknowledge_and_wait(&link, bounded(recoveries.recv()).await.unwrap()).await;

    // Start a switch, then pause its preflight while a lag snapshot arrives on
    // the current watch stream and puts pump into recovered().
    let switching = switch(link.clone(), "/b.jsonl").await;
    bounded(entered_rx.recv()).await.unwrap();
    a.send(Ok(snapshot_message(session("a", Some(6))))).unwrap();
    let pending = bounded(recoveries.recv()).await.unwrap();
    while !link.recovering.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }

    // Now preflight finishes and sends SwitchRequest while pump is in recovered().
    gate.add_permits(1);
    assert_eq!(bounded(switching).await.unwrap(), None);
    assert_eq!(link.id(), "a");

    acknowledge(pending);
    a.send(Ok(marker())).unwrap();
    assert!(matches!(
        bounded(root.news.recv()).await.unwrap(),
        News::Event(Event::Notice { message, .. }) if message == "after all preceding updates"
    ));
    drop(root);
    bounded(pumping).await.unwrap();
}
