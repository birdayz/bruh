//! The attached adapter projects the shared typed Watch stream, not journal I/O.

use super::*;

fn link() -> (
    Link,
    mpsc::UnboundedReceiver<News>,
    mpsc::UnboundedReceiver<bruh_tui::link::Recovery>,
) {
    let (news, rx) = mpsc::unbounded_channel();
    let (recoveries, recovery_rx) = mpsc::unbounded_channel();
    (
        Link::new(
            Channel::unix("/unused/bruh-test.sock").client(),
            "conversation".into(),
            State::default(),
            news,
            recoveries,
        ),
        rx,
        recovery_rx,
    )
}

fn update(agent: &str, change: Change) -> pb::AgentUpdate {
    pb::AgentUpdate {
        agent: agent.into(),
        change: Some(change),
        ..Default::default()
    }
}

fn result(id: &str) -> pb::Entry {
    pb::Entry {
        kind: Some(EntryKind::ToolResult(Box::new(pb::ToolResult {
            id: id.into(),
            output: "done".into(),
            ..Default::default()
        }))),
        ..Default::default()
    }
}

/// What the adapter handed the terminal: one change to the root.
#[track_caller]
fn root_change(news: News) -> Change {
    match news {
        News::Root(change) => change,
        other => panic!("expected a root change, got {other:?}"),
    }
}

#[tokio::test]
async fn core_errors_and_display_notices_are_forwarded_as_sent() {
    let (link, mut news, _recoveries) = link();
    for running_turn in [None, Some(7)] {
        link.state.lock().unwrap().running_turn = running_turn;
        link.apply_root(update(
            "",
            Change::Notice(Box::new(pb::Notice {
                level: pb::notice::Level::LEVEL_ERROR.into(),
                text: "input rejected".into(),
                core_error: true,
                ..Default::default()
            })),
        ));
        assert!(matches!(root_change(news.try_recv().unwrap()),
            Change::Notice(notice) if notice.core_error && notice.text == "input rejected"));
        link.apply_root(update(
            "",
            Change::Notice(Box::new(pb::Notice {
                level: pb::notice::Level::LEVEL_ERROR.into(),
                text: "display-only failure".into(),
                ..Default::default()
            })),
        ));
        assert!(matches!(root_change(news.try_recv().unwrap()),
            Change::Notice(notice)
                if !notice.core_error && notice.source.is_none() && notice.text == "display-only failure"));
        assert!(news.try_recv().is_err());
    }
}

#[tokio::test]
async fn every_agents_computer_follows_its_status_and_the_root_redraws_the_table() {
    use bruh_tui::computers::{Attached, Connection};
    use bruh_tui::link::AgentTable;
    let (link, _news, _recoveries) = link();
    let mut table = AgentTable::subscribe(&link);
    let status = |name: &str, connection: Option<pb::execution_target::Connection>| {
        Box::new(pb::AgentStatus {
            name: name.into(),
            execution: connection
                .map(|connection| pb::ExecutionTarget {
                    computer: "devbox".into(),
                    endpoint: "sandbox_host devbox".into(),
                    cwd: "/workspace".into(),
                    connection: connection.into(),
                    ..Default::default()
                })
                .into(),
            ..Default::default()
        })
    };
    let devbox = |connection| Attached {
        id: "devbox".into(),
        endpoint: "sandbox_host devbox".into(),
        cwd: "/workspace".into(),
        connection,
    };
    use pb::execution_target::Connection as Wire;
    assert_eq!(link.computer(bruh_agents::ROOT), None);

    link.apply_root(update(
        "",
        Change::Status(status(bruh_agents::ROOT, Some(Wire::CONNECTION_CONNECTED))),
    ));
    assert_eq!(
        link.computer(bruh_agents::ROOT),
        Some(devbox(Connection::Connected))
    );
    assert!(table.has_changed().unwrap());
    table.mark_unchanged();
    // An unrelated status change leaves the table alone.
    link.apply_root(update(
        "",
        Change::Status(status(bruh_agents::ROOT, Some(Wire::CONNECTION_CONNECTED))),
    ));
    assert!(!table.has_changed().unwrap());

    link.apply_child(update(
        "worker",
        Change::Status(status("worker", Some(Wire::CONNECTION_DISCONNECTED))),
    ));
    assert_eq!(
        link.computer("worker"),
        Some(devbox(Connection::Disconnected))
    );
    link.apply_root(update("", Change::Status(status(bruh_agents::ROOT, None))));
    assert_eq!(link.computer(bruh_agents::ROOT), None);
    assert!(link.computer("worker").is_some());
}

#[tokio::test]
async fn typed_usage_dispatch_and_result_enrichment_are_forwarded_without_a_second_completion() {
    let (link, mut news, _recoveries) = link();
    link.apply_root(update(
        "",
        Change::Entry(Box::new(pb::Entry {
            kind: Some(EntryKind::ToolCall(Box::new(pb::ToolCall {
                id: "call".into(),
                name: "bash".into(),
                args: "{}".into(),
                ..Default::default()
            }))),
            ..Default::default()
        })),
    ));
    assert!(matches!(
        root_change(news.try_recv().unwrap()),
        Change::Entry(entry) if matches!(&entry.kind, Some(EntryKind::ToolCall(call)) if call.id == "call")
    ));
    link.apply_root(update(
        "",
        Change::Status(Box::new(pb::AgentStatus {
            last_step_usage: pb::StepUsage {
                input: 10,
                cached_input: 3,
                cache_write: 2,
                output: 7,
                reasoning: 4,
                elapsed_ms: 55,
                ttft_ms: Some(20),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })),
    ));
    let Change::Status(status) = root_change(news.try_recv().unwrap()) else {
        panic!("expected the status with the step's usage")
    };
    let usage = status
        .last_step_usage
        .as_option()
        .expect("exact step usage");
    assert_eq!(
        (
            usage.input,
            usage.cached_input,
            usage.cache_write,
            usage.output,
            usage.reasoning
        ),
        (10, 3, 2, 7, 4)
    );
    assert_eq!((usage.elapsed_ms, usage.ttft_ms), (55, Some(20)));
    assert!(!usage.auxiliary);
    link.apply_root(update(
        "",
        Change::Status(Box::new(pb::AgentStatus {
            activity: pb::Call {
                id: Some("call".into()),
                tool: "bash".into(),
                of: Some(2),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })),
    ));
    assert!(
        matches!(root_change(news.try_recv().unwrap()), Change::Status(status)
            if status.activity.id.as_deref() == Some("call") && status.activity.of == Some(2))
    );
    link.apply_root(update("", Change::Entry(Box::new(result("call")))));
    assert!(matches!(
        root_change(news.try_recv().unwrap()),
        Change::Entry(entry) if entry == Box::new(result("call"))
    ));
    let mut enriched = result("call");
    if let Some(EntryKind::ToolResult(result)) = &mut enriched.kind {
        result.images.push(pb::ToolImage {
            media_type: "image/png".into(),
            data: "aW1hZ2U=".into(),
            ..Default::default()
        });
    }
    link.apply_root(update("", Change::Entry(Box::new(enriched))));
    assert!(
        news.try_recv().is_err(),
        "an enrichment must not count/print a second ToolEnd"
    );
    let transcript = bruh_tui::link::AgentTable::transcript(&link, bruh_agents::ROOT).unwrap();
    assert!(
        matches!(&transcript.items[1].kind, Some(EntryKind::ToolResult(result)) if result.images.len() == 1)
    );
}

#[tokio::test]
async fn sealed_failed_attempt_entries_reach_the_terminal_marked_for_both_retry_boundaries() {
    for fallback in [false, true] {
        let (link, mut news, _recoveries) = link();
        link.apply_root(update(
            "",
            Change::Delta(Box::new(pb::Delta {
                text: "failed fragment".into(),
                ..Default::default()
            })),
        ));
        assert!(matches!(
            root_change(news.try_recv().unwrap()),
            Change::Delta(delta) if delta.text == "failed fragment"
        ));
        let notice = if fallback {
            pb::Notice {
                source: Some("provider_retry".into()),
                text: "provider_retry: switched path".into(),
                ..Default::default()
            }
        } else {
            pb::Notice {
                retry: pb::RetryNotice {
                    reset_output: true,
                    attempt: 1,
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            }
        };
        link.apply_root(update("", Change::Notice(Box::new(notice.clone()))));
        assert!(matches!(
            root_change(news.try_recv().unwrap()),
            Change::Notice(forwarded) if *forwarded == notice
        ));
        for text in [
            "failed fragment",
            "*Provider attempt failed · partial output above.*",
        ] {
            link.apply_root(update(
                "",
                Change::Entry(Box::new(pb::Entry {
                    kind: Some(EntryKind::Message(Box::new(pb::Message {
                        role: pb::message::Role::ROLE_ASSISTANT.into(),
                        text: text.into(),
                        ..Default::default()
                    }))),
                    failed_attempt: Some(true),
                    ..Default::default()
                })),
            ));
        }
        for text in [
            "failed fragment",
            "*Provider attempt failed · partial output above.*",
        ] {
            assert!(
                matches!(root_change(news.try_recv().unwrap()), Change::Entry(entry)
                    if entry.failed_attempt == Some(true)
                        && matches!(&entry.kind, Some(EntryKind::Message(message)) if message.text == text)),
                "the terminal, which sealed this retry draft, is told it is a failed attempt"
            );
        }
        assert!(news.try_recv().is_err());
        let cached = bruh_tui::link::AgentTable::transcript(&link, bruh_agents::ROOT).unwrap();
        assert_eq!(
            cached.items.len(),
            2,
            "snapshot/replay must retain sealed failed output"
        );
        link.apply_root(update(
            "",
            Change::Entry(Box::new(pb::Entry {
                kind: Some(EntryKind::Message(Box::new(pb::Message {
                    role: pb::message::Role::ROLE_ASSISTANT.into(),
                    text: "success".into(),
                    ..Default::default()
                }))),
                ..Default::default()
            })),
        ));
        assert!(
            matches!(root_change(news.try_recv().unwrap()), Change::Entry(entry)
                if entry.failed_attempt.is_none()
                    && matches!(&entry.kind, Some(EntryKind::Message(message)) if message.text == "success"))
        );
    }
}

#[tokio::test]
async fn interrupted_repairs_reach_the_terminal_with_their_turn_end() {
    let (link, mut news, _recoveries) = link();
    let mut repaired = result("interrupted");
    if let Some(EntryKind::ToolResult(result)) = &mut repaired.kind {
        result.synthetic = Some(pb::SyntheticResultKind::MayHaveRun.into());
    }
    link.apply_root(update("", Change::Entry(Box::new(repaired.clone()))));
    assert!(matches!(
        root_change(news.try_recv().unwrap()),
        Change::Entry(entry) if *entry == repaired
    ));
    assert!(news.try_recv().is_err());
    link.apply_root(update(
        "",
        Change::TurnEnded(Box::new(pb::TurnEnded {
            reason: pb::turn_ended::Reason::REASON_STOPPED.into(),
            interrupted: vec![repaired],
            ..Default::default()
        })),
    ));
    let Change::TurnEnded(ended) = root_change(news.try_recv().unwrap()) else {
        panic!("expected turn end")
    };
    assert_eq!(
        ended.reason.as_known(),
        Some(pb::turn_ended::Reason::REASON_STOPPED)
    );
    assert!(matches!(
        &ended.interrupted[0].kind,
        Some(EntryKind::ToolResult(result))
            if result.synthetic == Some(pb::SyntheticResultKind::MayHaveRun.into())
    ));
    assert_eq!(link.state.lock().unwrap().running_turn, None);
    assert!(news.try_recv().is_err());
}

#[tokio::test]
async fn snapshot_replaces_child_history_and_exposes_a_recovery_barrier() {
    let (link, _news, mut recoveries) = link();
    link.apply_child(update("worker", Change::Entry(Box::new(result("old")))));
    let revision = bruh_tui::link::AgentTable::transcript(&link, "worker")
        .unwrap()
        .revision;
    let snapshot = pb::Snapshot {
        human_turns: Some(7),
        running_turn: Some(9),
        title: "shared title".into(),
        agents: vec![
            pb::Agent {
                status: pb::AgentStatus {
                    name: bruh_agents::ROOT.into(),
                    ..Default::default()
                }
                .into(),
                streaming_text: "live output".into(),
                ..Default::default()
            },
            pb::Agent {
                status: pb::AgentStatus {
                    name: "worker".into(),
                    ..Default::default()
                }
                .into(),
                transcript: vec![result("new")],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let (tasks, _task_rx) = bruh_core::event::channel();
    let applied = link
        .apply(
            pb::WatchResponse {
                update: Some(Update::Snapshot(Box::new(snapshot))),
                ..Default::default()
            },
            &tasks,
        )
        .unwrap();
    let mut recovery = recoveries.try_recv().unwrap();
    assert_eq!(recovery.running_turn, Some(9));
    assert_eq!(recovery.human_turns, 7);
    assert_eq!(recovery.streaming_text, "live output");
    assert_eq!(recovery.title.as_deref(), Some("shared title"));
    let transcript = bruh_tui::link::AgentTable::transcript(&link, "worker").unwrap();
    assert!(transcript.revision > revision);
    assert!(matches!(&transcript.items[..], [entry] if *entry == result("new")));
    recovery.applied.take().unwrap().send(()).unwrap();
    applied.await.unwrap();
}

#[tokio::test]
async fn the_browser_view_shows_the_browsers_watch_lists() {
    use bruh_tui::BrowserView as _;
    let (link, _news, mut recoveries) = link();
    let mut changes = link.changes();
    assert!(link.agents().is_empty());
    let (tasks, _task_rx) = bruh_core::event::channel();
    let list = |browsers: Vec<pb::BrowserStatus>| pb::BrowserList {
        browsers,
        ..Default::default()
    };
    let root = pb::BrowserStatus {
        agent: bruh_agents::ROOT.into(),
        running: true,
        viewport_width: 1280,
        viewport_height: 800,
        tabs: vec![pb::BrowserTab {
            id: "tab-1".into(),
            url: "https://shop.test/".into(),
            title: "Shop".into(),
            ..Default::default()
        }],
        active_tab: "tab-1".into(),
        control: pb::BrowserControl::BROWSER_CONTROL_HUMAN.into(),
        recorded_steps: 2,
        ..Default::default()
    };
    let worker = pb::BrowserStatus {
        agent: "worker".into(),
        control: pb::BrowserControl::BROWSER_CONTROL_AGENT.into(),
        ..Default::default()
    };
    link.apply(
        pb::WatchResponse {
            update: Some(Update::Browsers(Box::new(list(vec![
                root.clone(),
                worker.clone(),
            ])))),
            ..Default::default()
        },
        &tasks,
    );
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();
    assert_eq!(link.agents(), [bruh_agents::ROOT, "worker"]);
    let status = link.status(bruh_agents::ROOT).await.unwrap();
    assert!(status.running && status.human);
    assert_eq!(status.viewport, (1280, 800));
    assert_eq!(status.active_tab.as_deref(), Some("tab-1"));
    assert_eq!(status.tabs[0].title, "Shop");
    assert_eq!(status.recorded_steps, 2);
    let status = link.status("worker").await.unwrap();
    assert!(!status.running && !status.human && status.active_tab.is_none());
    assert!(link.status("nobody").await.is_none());
    // The daemon attaches the human's steps to messages; none are held here.
    assert!(link.take_activity(bruh_agents::ROOT).await.is_none());

    // A replacement snapshot replaces the list with its own.
    let snapshot = pb::Snapshot {
        agents: vec![pb::Agent {
            status: pb::AgentStatus {
                name: bruh_agents::ROOT.into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }],
        browsers: list(vec![worker]).into(),
        ..Default::default()
    };
    let applied = link
        .apply(
            pb::WatchResponse {
                update: Some(Update::Snapshot(Box::new(snapshot))),
                ..Default::default()
            },
            &tasks,
        )
        .unwrap();
    assert!(changes.has_changed().unwrap());
    assert_eq!(link.agents(), ["worker"]);
    assert!(link.status(bruh_agents::ROOT).await.is_none());
    recoveries
        .try_recv()
        .unwrap()
        .applied
        .take()
        .unwrap()
        .send(())
        .unwrap();
    applied.await.unwrap();
}

#[test]
fn remote_catalog_pages_with_stable_order_and_matching_filters() {
    let summaries = vec![("a", 1, "p"), ("b", 2, "p"), ("c", 2, "p"), ("d", 3, "q")]
        .into_iter()
        .map(|(id, activity, cwd)| pb::ConversationSummary {
            id: id.into(),
            path: Some(format!("/{id}.jsonl")),
            activity,
            cwd: cwd.into(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let query = SessionQuery {
        project: Some("p".into()),
        limit: 2,
        after: None,
    };
    let first = session_page(summaries.clone(), &query).unwrap();
    assert_eq!(
        first
            .sessions
            .iter()
            .map(|s| s.path.to_str().unwrap())
            .collect::<Vec<_>>(),
        ["/c.jsonl", "/b.jsonl"]
    );
    let next = SessionQuery {
        after: first.next,
        ..query.clone()
    };
    let second = session_page(summaries.clone(), &next).unwrap();
    assert_eq!(second.sessions.len(), 1);
    assert_eq!(second.sessions[0].path, Path::new("/a.jsonl"));
    assert!(second.next.is_none());
    assert!(
        session_page(
            summaries.clone(),
            &SessionQuery {
                project: None,
                ..next
            }
        )
        .is_err()
    );
    assert!(session_page(summaries, &SessionQuery { limit: 0, ..query }).is_err());
}

#[test]
fn detach_hint_is_a_complete_pasteable_command() {
    assert_eq!(
        detach_hint(
            "bruh",
            "abc",
            Some(Path::new("/home/u/.bruh/sessions/2026-01-01-x.jsonl")),
            None,
            None
        ),
        "detached from conversation abc; reattach with:\n\
         bruh --attach --resume /home/u/.bruh/sessions/2026-01-01-x.jsonl"
    );
    assert_eq!(
        detach_hint(
            "./target/debug/bruh",
            "abc",
            Some(Path::new("/home/a b/it's.jsonl")),
            Some(Path::new("/run/my sock")),
            None
        ),
        "detached from conversation abc; reattach with:\n\
         ./target/debug/bruh --attach --socket '/run/my sock' --resume '/home/a b/it'\\''s.jsonl'"
    );
    assert_eq!(
        detach_hint("bruh", "abc", None, None, None),
        "detached from conversation abc"
    );
}

#[test]
fn detaching_while_disconnected_says_nothing_was_stopped_and_still_offers_the_way_back() {
    assert_eq!(
        detach_hint(
            "bruh",
            "abc",
            Some(Path::new("/s/x.jsonl")),
            None,
            Some("connection refused")
        ),
        "not connected to the daemon: connection refused; anything it was running was not stopped\n\
         detached from conversation abc; reattach with:\n\
         bruh --attach --resume /s/x.jsonl"
    );
    assert_eq!(
        detach_hint("bruh", "abc", None, None, Some("gone")),
        "not connected to the daemon: gone; anything it was running was not stopped\n\
         detached from conversation abc"
    );
}
