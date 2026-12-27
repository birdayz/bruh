use super::*;

fn proto(entries: &[SettledEntry]) -> Vec<pb::Entry> {
    entries.iter().map(SettledEntry::to_proto).collect()
}

fn cursor(view: &AgentView, start: u64, end: u64) -> pb::TranscriptCursor {
    pb::TranscriptCursor {
        agent: view.status.name.clone(),
        epoch: view.epoch,
        start,
        end,
        revision: view.revision,
        ..Default::default()
    }
}

fn history() -> AgentView {
    AgentView::with_history(
        bruh_agents::ROOT,
        [
            Item::user("one"),
            Item::assistant("first"),
            Item::user("two"),
            Item::assistant("second"),
        ],
    )
}

fn result(id: &str, images: bool) -> Item {
    Item::ToolResult {
        id: id.into(),
        output: "result".into(),
        output_kind: Default::default(),
        metadata: Default::default(),
        is_error: false,
        elapsed: None,
        presentation: None,
        synthetic: None,
        images: if images {
            vec![bruh_core::item::Image {
                media_type: "image/png".into(),
                data: "aGVsbG8=".into(),
            }]
        } else {
            vec![]
        },
    }
}

#[test]
fn cached_interval_gets_exactly_its_missing_suffix_and_fresh_ephemeral_state() {
    let mut view = history();
    view.fold(&Event::TextDelta("new live text".into()));
    view.fold(&Event::ReasoningDelta("new live reasoning".into()));
    view.delivery = Some(pb::Delivery {
        revision: 9,
        ..Default::default()
    });
    let ordinary = view.snapshot(usize::MAX);
    for (start, end) in [(0, 0), (0, 2), (1, 3), (2, 4), (4, 4)] {
        let offered = cursor(&view, start, end);
        let resumed = view.snapshot_with_cache(usize::MAX, Some(&offered));
        assert!(resumed.transcript_resumed);
        assert_eq!(resumed.transcript_start, end);
        assert_eq!(resumed.transcript, proto(&view.transcript[end as usize..]));
        let mut joined = proto(&view.transcript[start as usize..end as usize]);
        joined.extend(resumed.transcript.clone());
        assert_eq!(joined, proto(&view.transcript[start as usize..]));
        assert_eq!(resumed.status, ordinary.status);
        assert_eq!(resumed.delivery, ordinary.delivery);
        assert_eq!(resumed.last_prompt, ordinary.last_prompt);
        assert_eq!(resumed.last_prompt.text, "two");
        assert_eq!(resumed.streaming_text, "new live text");
        assert_eq!(resumed.streaming_reasoning, "new live reasoning");
        assert_eq!(resumed.transcript_epoch, ordinary.transcript_epoch);
        assert_eq!(resumed.transcript_revision, ordinary.transcript_revision);
    }
}

#[test]
fn a_paused_agent_resumes_entries_without_reviving_cached_runtime_state() {
    let mut view = history();
    let offered = cursor(&view, 0, view.transcript.len() as u64);
    view.status.state = pb::AgentState::AGENT_STATE_PAUSED.into();
    view.status.paused_reason = "journal failure; waiting for the human".into();
    let resumed = view.snapshot_with_cache(usize::MAX, Some(&offered));
    assert!(resumed.transcript_resumed);
    assert!(resumed.transcript.is_empty());
    assert_eq!(resumed.status.state, pb::AgentState::AGENT_STATE_PAUSED);
    assert_eq!(
        resumed.status.paused_reason,
        "journal failure; waiting for the human"
    );
}

#[test]
fn stale_epochs_revisions_and_invalid_or_overflowing_intervals_fall_back() {
    let view = history();
    let ordinary = view.snapshot(20);
    let valid = cursor(&view, 1, 4);
    let mut bad = valid.clone();
    bad.epoch = valid.epoch.wrapping_add(1);
    let mut stale_revision = valid.clone();
    stale_revision.revision += 1;
    let mut inverted = valid.clone();
    inverted.start = 5;
    let mut ahead = valid.clone();
    ahead.end = 5;
    let mut overflow = valid.clone();
    overflow.end = u64::MAX;
    let mut overflow_start = overflow.clone();
    overflow_start.start = u64::MAX;
    for invalid in [
        bad,
        stale_revision,
        inverted,
        ahead,
        overflow,
        overflow_start,
    ] {
        assert_eq!(view.snapshot_with_cache(20, Some(&invalid)), ordinary);
    }
}

#[test]
fn missing_suffix_must_fit_the_exact_encoded_byte_budget() {
    let mut large = result("test", false);
    if let Item::ToolResult { output, .. } = &mut large {
        *output = "x".repeat(16_384).into();
    }
    let view = AgentView::with_history(
        "root",
        [
            Item::user("start"),
            Item::ToolCall {
                id: "test".into(),
                name: "bash".into(),
                args: "{}".into(),
                opaque: None,
            },
            large,
            Item::assistant("done"),
        ],
    );
    let offered = cursor(&view, 0, 1);
    let bytes: usize = proto(&view.transcript[1..])
        .iter()
        .map(|entry| entry.encoded_len() as usize)
        .sum();
    let resumed = view.snapshot_with_cache(bytes, Some(&offered));
    assert!(resumed.transcript_resumed);
    assert_eq!(resumed.transcript, proto(&view.transcript[1..]));
    assert_eq!(
        view.snapshot_with_cache(bytes - 1, Some(&offered)),
        view.snapshot(bytes - 1)
    );
    assert_eq!(view.snapshot(bytes - 1).transcript_start, 3);
    let complete = cursor(&view, 0, 4);
    assert!(
        view.snapshot_with_cache(0, Some(&complete))
            .transcript_resumed
    );
}

#[test]
fn a_missing_result_cannot_resume_without_its_preceding_call() {
    let mut view = AgentView::with_history(
        bruh_agents::ROOT,
        [
            Item::user("start"),
            Item::ToolCall {
                id: "pending".into(),
                name: "bash".into(),
                args: "{}".into(),
                opaque: Default::default(),
            },
            Item::assistant("still working"),
        ],
    );
    // The browser trimmed an unresolved call before disconnecting. Its
    // epoch, revision and bounds remain valid when the result later arrives.
    let trimmed = cursor(&view, 2, 3);
    view.fold(&Event::Item(result("pending", false)));
    assert_eq!(view.revision, trimmed.revision);
    assert_eq!(
        view.snapshot_with_cache(usize::MAX, Some(&trimmed)),
        view.snapshot(usize::MAX)
    );

    // Keeping the call in either the cache or the missing suffix is safe.
    for (start, end) in [(1, 3), (0, 1)] {
        let offered = cursor(&view, start, end);
        let resumed = view.snapshot_with_cache(usize::MAX, Some(&offered));
        assert!(resumed.transcript_resumed);
        assert_eq!(resumed.transcript, proto(&view.transcript[end as usize..]));
    }

    // A result whose call is unknown is not safe to join to a cached window.
    let mut unknown = AgentView::with_history(bruh_agents::ROOT, [Item::assistant("cached")]);
    let offered = cursor(&unknown, 0, 1);
    unknown.fold(&Event::Item(result("unknown", false)));
    assert!(
        !unknown
            .snapshot_with_cache(usize::MAX, Some(&offered))
            .transcript_resumed
    );
}

#[test]
fn enrichment_invalidates_even_an_up_to_date_cached_entry_count() {
    let mut view = AgentView::with_history(bruh_agents::ROOT, [result("a", false)]);
    let offered = cursor(&view, 0, 1);
    assert_eq!(view.revision, 0);
    let changes = view.fold(&Event::Item(result("a", true)));
    assert_eq!(changes.len(), 1);
    assert_eq!(view.revision, 1);
    assert!(view.fold(&Event::Item(result("a", true))).is_empty());
    assert_eq!(view.revision, 1);
    let snapshot = view.snapshot_with_cache(usize::MAX, Some(&offered));
    assert!(!snapshot.transcript_resumed);
    assert_eq!(snapshot.transcript_revision, 1);
    assert_eq!(snapshot.transcript.len(), 1);
    let Some(Kind::ToolResult(result)) = &snapshot.transcript[0].kind else {
        panic!("tool result")
    };
    assert_eq!(result.images.len(), 1);
    // Replaying a journal through the same settle path carries the revision too.
    let replay = AgentView::with_history(
        bruh_agents::ROOT,
        [self::result("a", false), self::result("a", true)],
    );
    assert_eq!(replay.snapshot(usize::MAX).transcript_revision, 1);
}

#[tokio::test]
async fn each_entry_publication_has_its_own_revision_and_other_updates_do_not() {
    let directory = tempfile::tempdir().unwrap();
    let conversation = super::retry_tests::conversation(directory.path());
    let (_, mut watcher) = conversation.watch();
    for id in ["a", "b"] {
        conversation
            .root_news(News::Event(Event::Item(result(id, false))))
            .await;
        let response = watcher.try_recv().unwrap();
        let Some(Update::Agent(update)) = &response.update else {
            panic!("agent update")
        };
        assert_eq!(update.transcript_revision, Some(0));
    }
    conversation
        .root_news(News::Ended(driver::Ended {
            error: None,
            interrupted: Some(vec![result("a", true), result("b", true)]),
            phase: Phase::Idle,
            cost: Cost::default(),
        }))
        .await;
    for revision in [1, 2] {
        let response = watcher.try_recv().unwrap();
        let Some(Update::Agent(update)) = &response.update else {
            panic!("agent update")
        };
        assert!(matches!(update.change, Some(Change::Entry(_))));
        assert_eq!(update.transcript_revision, Some(revision));
    }
    let response = watcher.try_recv().unwrap();
    let Some(Update::Inbox(inbox)) = &response.update else {
        panic!("turn completion must refresh its authoritative inbox")
    };
    assert!(inbox.empty);
    assert!(inbox.pending.is_empty());
    for _ in 0..2 {
        let response = watcher.try_recv().unwrap();
        let Some(Update::Agent(update)) = &response.update else {
            panic!("agent update")
        };
        assert!(!matches!(update.change, Some(Change::Entry(_))));
        assert_eq!(update.transcript_revision, None);
    }
    assert!(watcher.try_recv().is_err());
    assert_eq!(conversation.watch().0.agents[0].transcript_revision, 2);
}

#[test]
fn agents_resume_independently_with_their_own_budgets_and_recovery_never_resumes() {
    let directory = tempfile::tempdir().unwrap();
    let conversation = super::retry_tests::conversation(directory.path());
    let large = Item::assistant("x".repeat(crate::window::AGENT_BUDGET + 100));
    let offered = {
        let mut view = conversation.view.lock().unwrap();
        view.agents[0].settle(stored_entry(&large));
        view.agents.push(AgentView::with_history("helper", [large]));
        view.agents
            .iter()
            .map(|agent| cursor(agent, 0, 0))
            .collect::<Vec<_>>()
    };
    let (resumed, mut watcher) = conversation.watch_with_cache(&offered);
    assert!(resumed.agents[0].transcript_resumed);
    assert!(!resumed.agents[1].transcript_resumed);
    // A lagged watcher is rebuilt using ordinary watch(), without old cursors.
    for _ in 0..=BACKLOG {
        conversation.publish(update(
            bruh_agents::ROOT,
            notice(pb::notice::Level::LEVEL_INFO, "lag".into()),
        ));
    }
    assert!(matches!(
        watcher.try_recv(),
        Err(broadcast::error::TryRecvError::Lagged(_))
    ));
    let (replacement, _) = conversation.watch();
    assert!(
        replacement
            .agents
            .iter()
            .all(|agent| !agent.transcript_resumed)
    );
    assert_eq!(
        replacement.agents[0].transcript,
        resumed.agents[0].transcript
    );
}
