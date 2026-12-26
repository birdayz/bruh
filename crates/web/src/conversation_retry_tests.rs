use super::*;

fn boundary(fallback: bool) -> Event {
    if fallback {
        Event::Notice {
            source: "provider_retry".into(),
            message: "switching transport".into(),
        }
    } else {
        Event::Retry {
            attempt: 1,
            max_retries: 5,
            delay: Duration::from_millis(200),
            error: "stream interrupted".into(),
            reset_output: true,
        }
    }
}

fn texts(entries: &[impl std::borrow::Borrow<pb::Entry>]) -> Vec<&str> {
    entries
        .iter()
        .filter_map(|entry| match &entry.borrow().kind {
            Some(Kind::Message(message)) => Some(message.text.as_str()),
            Some(Kind::Reasoning(reasoning)) => Some(reasoning.text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn retry_boundaries_seal_display_only_partials_before_fresh_deltas_and_items() {
    for fallback in [false, true] {
        let mut view = AgentView::new("root");
        for event in [
            Event::TextDelta("failed ".into()),
            Event::ReasoningDelta("failed reasoning".into()),
            Event::TextDelta("prose".into()),
        ] {
            view.fold(&event);
        }
        assert!(view.has_draft());
        assert!(is_retry_boundary(&boundary(fallback)));
        let changes = view.fold(&boundary(fallback));
        assert_eq!(changes.len(), 4);
        assert!(
            changes[1..]
                .iter()
                .all(|change| matches!(change, Change::Entry(_)))
        );
        let Some(Change::Notice(notice)) = changes.first() else {
            panic!("the boundary notice must precede the sealed entries");
        };
        assert_eq!(notice.level, pb::notice::Level::LEVEL_RETRY);
        assert!(!view.has_draft());
        let sealed = view.snapshot(usize::MAX);
        assert!(sealed.streaming_text.is_empty());
        assert!(sealed.streaming_reasoning.is_empty());
        assert_eq!(
            texts(&sealed.transcript),
            vec![
                "failed reasoning",
                "failed prose",
                "*Provider attempt failed · partial output above.*",
            ]
        );
        view.fold(&Event::ReasoningDelta("successful reasoning".into()));
        view.fold(&Event::TextDelta("successful prose".into()));
        assert_eq!(view.snapshot(usize::MAX).streaming_text, "successful prose");
        assert_eq!(
            view.snapshot(usize::MAX).streaming_reasoning,
            "successful reasoning"
        );
        let items = [
            Item::Reasoning {
                text: "successful reasoning".into(),
                opaque: None,
            },
            Item::assistant("successful prose"),
        ];
        for item in &items {
            let changes = view.fold(&Event::Item(item.clone()));
            assert!(matches!(changes.as_slice(), [Change::Entry(_)]));
        }
        assert!(!view.has_draft());
        let text = texts(&view.transcript);
        assert_eq!(text.iter().filter(|t| **t == "successful prose").count(), 1);
        assert_eq!(text.iter().filter(|t| **t == "failed prose").count(), 1);
        assert_eq!(view.cost.steps, 0);
        // Only the successful response's Items can reconstruct journal history.
        let resumed = AgentView::with_history("root", items);
        assert_eq!(
            texts(&resumed.transcript),
            vec!["successful reasoning", "successful prose"]
        );
    }
}

#[test]
fn retry_boundaries_leave_no_output_retries_as_notices_only() {
    for fallback in [false, true] {
        let mut view = AgentView::new("root");
        for _ in 0..2 {
            let changes = view.fold(&boundary(fallback));
            let [Change::Notice(notice)] = changes.as_slice() else {
                panic!("a no-output retry must only publish a notice");
            };
            assert_eq!(
                notice.level,
                if fallback {
                    pb::notice::Level::LEVEL_INFO
                } else {
                    pb::notice::Level::LEVEL_RETRY
                }
            );
            assert!(view.transcript.is_empty());
            assert!(!view.has_draft());
        }
        view.fold(&Event::TextDelta(" \n".into()));
        view.fold(&Event::ReasoningDelta("\t".into()));
        view.fold(&boundary(fallback));
        assert!(view.transcript.is_empty());
        assert!(!view.has_draft());
        view.fold(&Event::Item(Item::assistant("unstreamed success")));
        assert_eq!(texts(&view.transcript), vec!["unstreamed success"]);
    }
}

#[test]
fn auxiliary_retries_leave_main_text_and_reasoning_drafts_intact() {
    for fallback in [false, true] {
        let event = if fallback {
            Event::Notice {
                source: "provider_retry_auxiliary".into(),
                message: "switching auxiliary transport".into(),
            }
        } else {
            Event::Retry {
                attempt: 1,
                max_retries: 5,
                delay: Duration::from_millis(200),
                error: "auxiliary stream interrupted".into(),
                reset_output: false,
            }
        };
        let mut view = AgentView::new("root");
        view.fold(&Event::TextDelta("main ".into()));
        view.fold(&Event::ReasoningDelta("main reasoning".into()));
        assert!(!is_retry_boundary(&event));
        let changes = view.fold(&event);
        let [Change::Notice(notice)] = changes.as_slice() else {
            panic!("auxiliary retries must not seal the main draft");
        };
        assert_eq!(notice.level, pb::notice::Level::LEVEL_INFO);
        assert_eq!(view.text, "main ");
        assert_eq!(view.reasoning, "main reasoning");
        assert!(view.transcript.is_empty());
        view.fold(&Event::TextDelta("answer".into()));
        view.fold(&Event::Item(Item::Reasoning {
            text: "main reasoning".into(),
            opaque: None,
        }));
        view.fold(&Event::Item(Item::assistant("main answer")));
        assert!(!view.has_draft());
        assert_eq!(
            texts(&view.transcript),
            vec!["main reasoning", "main answer"]
        );
    }
}

#[test]
fn retry_boundaries_label_a_reasoning_only_partial() {
    for fallback in [false, true] {
        let mut view = AgentView::new("root");
        view.fold(&Event::ReasoningDelta("failed reasoning".into()));
        view.fold(&boundary(fallback));
        assert_eq!(
            texts(&view.transcript),
            vec![
                "failed reasoning",
                "*Provider attempt failed · partial output above.*",
            ]
        );
        // No fresh reasoning deltas: the successful item is still a new entry.
        view.fold(&Event::Item(Item::Reasoning {
            text: "successful reasoning".into(),
            opaque: None,
        }));
        assert_eq!(view.transcript.len(), 3);
        assert_eq!(texts(&view.transcript)[2], "successful reasoning");
    }
}

pub(super) fn conversation(directory: &std::path::Path) -> Arc<Conversation> {
    let (root, _) = driver::Root::scripted();
    let tasks = bruh_core::task::Tasks::new();
    let (updates, _) = broadcast::channel(BACKLOG);
    let agent = bruh_core::Agent::new(
        Arc::new(bruh_core::mock::Mock::new(
            serde_json::from_str(r#"{"steps":[]}"#).unwrap(),
        )),
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: directory.into(),
        },
    );
    Arc::new(Conversation {
        id: "retry-test".into(),
        schedule_project: directory.display().to_string(),
        path: directory.join("retry-test.jsonl"),
        ephemeral: false,
        store: Arc::new(bruh_session_store::LocalStore::new(directory).unwrap()),
        inbox: Inbox::new(),
        operations: tasks.activity(),
        processes: tasks.scope().clone(),
        commands: Commands::default(),
        snapshots: agent.snapshots(),
        agents: None,
        browsers: None,
        secrets: None,
        mcp: None,
        computers: None,
        stopper: root.stopper(),
        suspend: root.suspender(),
        view: Mutex::new(View {
            title: String::new(),
            title_revision: 0,
            agents: vec![AgentView::new(bruh_agents::ROOT)],
            turn: None,
            windows: HashMap::new(),
            browsers: Vec::new(),
            secrets: pb::SecretState::default(),
            mcp: None,
            context_files: Vec::new(),
            human_turns: 0,
            tasks: bruh_core::task::Tally::default(),
            task_list: Vec::new(),
            session_switch: None,
        }),
        updates,
        seq: Mutex::new(0),
        watchers: AtomicUsize::new(0),
        in_flight: AtomicUsize::new(0),
        last_watched: Mutex::new(Instant::now()),
        closing_started: CancellationToken::new(),
        halted: tokio_util::sync::CancellationToken::new(),
        closed: CancellationToken::new(),
        tasks: Mutex::new(Vec::new()),
        server: std::sync::Weak::new(),
        native: None,
        messaging: Mutex::new(None),
        messaging_scope: Mutex::new(None),
        switching: std::sync::atomic::AtomicBool::new(false),
        switch_kill: Mutex::new(None),
        closing: OnceCell::new(),
    })
}

#[tokio::test]
async fn partial_retry_publishes_its_notice_before_sealed_entries_without_a_snapshot() {
    for fallback in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let conversation = conversation(directory.path());
        let (_, mut watcher) = conversation.watch();
        // Alternating kinds create multiple client drafts. The notice discards
        // all of them before sealed aggregate entries restore failed output.
        for event in [
            Event::TextDelta("failed ".into()),
            Event::ReasoningDelta("failed reasoning".into()),
            Event::TextDelta("prose".into()),
        ] {
            conversation.root_news(News::Event(event)).await;
            assert!(matches!(
                &watcher.try_recv().unwrap().update,
                Some(Update::Agent(update)) if matches!(&update.change, Some(Change::Delta(_)))
            ));
        }
        conversation
            .root_news(News::Event(boundary(fallback)))
            .await;
        assert!(matches!(
            &watcher.try_recv().unwrap().update,
            Some(Update::Agent(update)) if matches!(&update.change,
                Some(Change::Notice(notice)) if notice.level == pb::notice::Level::LEVEL_RETRY)
        ));
        let mut entries = Vec::new();
        for _ in 0..3 {
            let response = watcher.try_recv().unwrap();
            let Some(Update::Agent(update)) = &response.update else {
                panic!("unexpected snapshot: {response:?}");
            };
            let Some(Change::Entry(entry)) = &update.change else {
                panic!("the sealed entries must follow the notice: {response:?}");
            };
            assert_eq!(update.transcript_revision, Some(0));
            entries.push((**entry).clone());
        }
        assert_eq!(texts(&entries)[0], "failed reasoning");
        assert_eq!(texts(&entries)[1], "failed prose");
        assert!(texts(&entries)[2].contains("Provider attempt failed"));
        // A subsequent no-output retry does not add another boundary or snapshot.
        conversation
            .root_news(News::Event(boundary(fallback)))
            .await;
        assert!(matches!(
            &watcher.try_recv().unwrap().update,
            Some(Update::Agent(update)) if matches!(&update.change, Some(Change::Notice(_)))
        ));
        assert!(watcher.try_recv().is_err());
        conversation
            .root_news(News::Event(Event::TextDelta("successful prose".into())))
            .await;
        conversation
            .root_news(News::Event(Event::Item(Item::assistant(
                "successful prose",
            ))))
            .await;
        let (snapshot, _) = conversation.watch();
        let root = &snapshot.agents[0];
        assert!(root.streaming_text.is_empty());
        assert_eq!(
            texts(&root.transcript)
                .iter()
                .filter(|text| **text == "successful prose")
                .count(),
            1
        );
        assert!(
            !conversation.path.exists(),
            "display sealing wrote a journal"
        );
    }
}

#[test]
fn a_steps_usage_stamps_each_reasoning_item_with_its_own_time() {
    let reasoning = |text: &str| Item::Reasoning {
        text: text.into(),
        opaque: None,
    };
    let answer = Item::assistant("done");
    let thought = |entries: &[SettledEntry]| -> Vec<Option<u64>> {
        entries
            .iter()
            .filter_map(|entry| match &entry.kind {
                Some(Kind::Reasoning(reasoning)) => Some(reasoning.thinking_ms),
                _ => None,
            })
            .collect()
    };
    let usage = |thinking: Vec<Option<Duration>>| Event::Usage {
        usage: Default::default(),
        elapsed: Duration::from_secs(3),
        ttft: None,
        thinking,
    };

    let mut view = AgentView::new("root");
    view.fold(&Event::ReasoningDelta("failed".into()));
    view.fold(&boundary(false));
    view.fold(&Event::ReasoningDelta("plan".into()));
    // Items still settle at once; the times follow with the usage.
    assert_eq!(
        view.fold(&Event::Item(reasoning("[Reasoning redacted]")))
            .len(),
        1
    );
    assert_eq!(view.fold(&Event::Item(reasoning("plan"))).len(), 1);
    assert_eq!(view.fold(&Event::Item(answer.clone())).len(), 1);
    let revision = view.revision;
    let changes = view.fold(&usage(vec![None, Some(Duration::from_millis(2400))]));
    let Some(Change::Status(status)) = changes.last() else {
        panic!("usage publishes the status");
    };
    let times: Vec<_> = status
        .last_step_usage
        .as_option()
        .unwrap()
        .reasoning_times
        .iter()
        .map(|time| (time.entry, time.ms))
        .collect();
    // Each names its entry by index (the failed attempt left two sealed
    // entries before them), and the entries say theirs.
    assert_eq!(times, [(2, None), (3, Some(2400))]);
    let indices: Vec<_> = view
        .transcript
        .iter()
        .filter_map(|entry| match &entry.kind {
            Some(Kind::Reasoning(reasoning)) => Some(reasoning.index),
            _ => None,
        })
        .collect();
    assert_eq!(indices, [0, 2, 3]);
    // The failed attempt's partial keeps none; the redacted item has none of
    // its own; the streamed one has its time.
    assert_eq!(thought(&view.transcript), [None, None, Some(2400)]);
    // Stamping enriched settled entries: the revision moves, and the status
    // that names them carries it, so a cache that sees it stays valid.
    assert_eq!(view.revision, revision + 1);
    let published = view.update(Change::Status(status.clone()));
    let Some(Update::Agent(update)) = &published.update else {
        panic!()
    };
    assert_eq!(update.transcript_revision, Some(revision + 1));
    // The next step's usage does not reach back.
    view.fold(&usage(vec![Some(Duration::from_millis(10))]));
    assert_eq!(thought(&view.transcript), [None, None, Some(2400)]);
    assert_eq!(view.revision, revision + 1);

    // Reloaded from the journal, the step's usage record gives the same times;
    // a journal from before the measurement gives none.
    let records = [
        SessionRecord::Item(reasoning("[Reasoning redacted]")),
        SessionRecord::Item(reasoning("plan")),
        SessionRecord::Item(answer.clone()),
        SessionRecord::Usage(
            bruh_core::session::UsageSample::timed(
                Default::default(),
                Duration::from_secs(3),
                None,
            )
            .thinking(vec![None, Some(Duration::from_millis(2400))]),
        ),
    ];
    let replay = AgentView::with_records("root", &records);
    assert_eq!(
        texts(&replay.transcript),
        ["[Reasoning redacted]", "plan", "done"]
    );
    assert_eq!(thought(&replay.transcript), [None, Some(2400)]);
    let old = AgentView::with_history("root", [reasoning("plan"), answer]);
    assert_eq!(thought(&old.transcript), [None]);
}
