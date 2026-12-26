use super::*;
use bruh_core::Role;
use bruh_core::action::Selection;
use bruh_core::item::{Image, MessageOrigin};
use bruh_core::provider::EffortOptions;
use bruh_core::tool::{Done, OutputKind, ResultMetadata, ToolPresentation};

fn wire<M: buffa::Message>(message: &M) -> M {
    M::decode_from_slice(&message.encode_to_vec()).unwrap()
}

use bruh_core::provider::ProviderId;

fn settings() -> Settings {
    Settings {
        provider: ProviderId::new("mock", "work"),
        model: "reasoning-model".into(),
        effort: Some("high".into()),
    }
}

#[test]
fn all_actions_round_trip_and_pending_action_identity_reaches_the_protocol() {
    let actions = [
        Action::Effort(None),
        Action::Effort(Some("high".into())),
        Action::CycleEffort,
        Action::InspectName,
        Action::Name(None),
        Action::Name(Some("A name".into())),
        Action::GenerateName,
        Action::Compact,
        Action::Select {
            provider: settings().provider,
            model: "reasoning-model".into(),
            effort: None,
        },
        Action::Select {
            provider: settings().provider,
            model: "reasoning-model".into(),
            effort: Some("high".into()),
        },
        Action::Resume("/sessions/a journal.jsonl".into()),
        Action::ChangeDirectory("../another project".into()),
    ];
    for action in actions {
        let pending = PendingAction {
            id: 23,
            generation: 42,
            action: action.clone(),
            running: true,
        };
        let proto = wire(&pending_action_to_proto(&pending));
        assert_eq!((proto.id, proto.generation, proto.running), (23, 42, true));
        // As the host reads the action back from a RunAction request.
        assert_eq!(
            proto.action.as_option().and_then(action_from_proto),
            Some(action)
        );
    }
    assert_eq!(action_from_proto(&pb::ActionSpec::default()), None);
    assert_eq!(
        action_from_proto(&pb::ActionSpec {
            kind: Some(ActionKind::Select(Box::default())),
            ..Default::default()
        }),
        None
    );
    // Presence of a marker, not its bool value, selects a no-argument action.
    assert_eq!(
        action_from_proto(&pb::ActionSpec {
            kind: Some(ActionKind::Compact(false)),
            ..Default::default()
        }),
        Some(Action::Compact)
    );
}

#[test]
fn inbox_keeps_fifo_action_ids_generations_and_settings_intent() {
    let inbox = bruh_core::Inbox::new();
    inbox.push_user("first");
    let id = inbox.push_action(Action::Select {
        provider: settings().provider,
        model: settings().model,
        effort: settings().effort,
    });
    inbox.push_user("last");
    let expected = inbox.snapshot();
    let proto = wire(&inbox_to_proto(&inbox));
    assert!(!proto.empty);
    assert_eq!(proto.generation, expected.generation);
    assert_eq!(proto.actions.len(), expected.actions.len());
    for (sent, action) in proto.actions.iter().zip(&expected.actions) {
        assert_eq!(
            (sent.id, sent.generation, sent.running),
            (action.id, action.generation, action.running)
        );
        assert_eq!(
            sent.action.as_option().and_then(action_from_proto),
            Some(action.action.clone())
        );
    }
    let kinds: Vec<_> = proto.pending.iter().map(|item| item.kind.clone()).collect();
    let [
        Some(PendingInputKind::Message(first)),
        Some(PendingInputKind::Action(action)),
        Some(PendingInputKind::Message(last)),
    ] = kinds.as_slice()
    else {
        panic!("lost input FIFO: {kinds:?}")
    };
    assert_eq!(first, "first");
    assert_eq!(last, "last");
    assert_eq!(action.id, id);
    assert_eq!(
        proto.session_path,
        expected
            .session_path
            .map(|path| path.display().to_string())
            .unwrap_or_default()
    );
    assert_eq!(
        proto.settings.as_option(),
        expected.settings.as_ref().map(settings_to_proto).as_ref()
    );
    match &expected.desired {
        Some(desired) => {
            let sent = proto.desired.as_option().unwrap();
            assert_eq!(
                sent.settings.as_option(),
                Some(&settings_to_proto(&desired.settings))
            );
            assert_eq!(sent.effort_label, desired.effort_label);
            assert_eq!(
                (sent.model_pending, sent.effort_pending),
                (desired.model_pending, desired.effort_pending)
            );
        }
        None => assert!(!proto.desired.is_set()),
    }
}

#[test]
fn settings_carry_their_provider_model_and_effort() {
    let info = wire(&settings_to_proto(&settings()));
    let provider = info.provider.as_option().unwrap();
    assert_eq!(
        (
            provider.r#type.as_str(),
            provider.name.as_str(),
            info.model.as_str(),
            info.effort.as_deref()
        ),
        ("mock", "work", "reasoning-model", Some("high"))
    );
    let default = wire(&settings_to_proto(&Settings {
        effort: None,
        ..settings()
    }));
    assert_eq!(default.effort, None);
}

/// The protocol's name for `kind`.
fn output_kind(kind: OutputKind) -> pb::OutputKind {
    match kind {
        OutputKind::Text => pb::OutputKind::OUTPUT_KIND_TEXT,
        OutputKind::Json => pb::OutputKind::OUTPUT_KIND_JSON,
        OutputKind::RawText => pb::OutputKind::OUTPUT_KIND_RAW_TEXT,
    }
}

/// `result` carries every field of `done`.
#[track_caller]
fn carries(result: &pb::ToolResult, done: &Done) {
    assert_eq!(result.output, done.text);
    assert_eq!(
        result.output_kind.as_known(),
        Some(output_kind(done.output_kind))
    );
    let metadata: ResultMetadata = result
        .metadata_json
        .as_deref()
        .map_or_else(Default::default, |json| serde_json::from_str(json).unwrap());
    assert_eq!(metadata, done.metadata);
    assert_eq!(
        result.elapsed_ms,
        done.elapsed.map(|elapsed| elapsed.as_millis() as u64)
    );
    assert_eq!(result.is_error, done.is_error);
    let (presentation_json, effects) =
        crate::effects::presentation_to_proto(done.presentation.as_ref());
    assert_eq!(result.presentation_json, presentation_json);
    assert_eq!(result.effects, effects);
    assert_eq!(
        result.synthetic.map(|kind| kind.as_known()),
        done.synthetic.map(|reason| Some(match reason {
            bruh_core::item::Synthetic::NeverRan => pb::SyntheticResultKind::NeverRan,
            bruh_core::item::Synthetic::MayHaveRun => pb::SyntheticResultKind::MayHaveRun,
        }))
    );
    let images: Vec<_> = result
        .images
        .iter()
        .map(|image| (image.media_type.as_str(), image.data.as_str()))
        .collect();
    let expected: Vec<_> = done
        .images
        .iter()
        .map(|image| (image.media_type.as_str(), image.data.as_str()))
        .collect();
    assert_eq!(images, expected);
}

#[test]
fn entries_keep_origins_tool_metadata_presentations_images_and_elapsed_time() {
    let presentation = ToolPresentation::Diff(bruh_core::tool::Diff {
        added: 1,
        removed: 0,
        lines: vec![bruh_core::tool::PresentationLine {
            kind: bruh_core::tool::PresentationKind::Added,
            text: "new line".into(),
            line: Some(4),
        }],
        path: Some("src/main.rs".into()),
    });
    let metadata = ResultMetadata {
        computer: Some("workstation".into()),
        notes: vec!["bounded output".into()],
        ..Default::default()
    };
    let entry = |item: &Item| wire(&item_to_entry(item)).kind.unwrap();
    for (item, role, origin) in [
        (
            Item::Message {
                role: Role::User,
                text: "runtime input".into(),
                origin: Some(MessageOrigin::Runtime),
                opaque: None,
            },
            pb::message::Role::ROLE_USER,
            pb::message::Origin::ORIGIN_RUNTIME,
        ),
        (
            Item::Message {
                role: Role::Assistant,
                text: "agent reply".into(),
                origin: Some(MessageOrigin::Agent),
                opaque: None,
            },
            pb::message::Role::ROLE_ASSISTANT,
            pb::message::Origin::ORIGIN_AGENT,
        ),
    ] {
        let Item::Message { text, .. } = &item else {
            unreachable!()
        };
        let EntryKind::Message(message) = entry(&item) else {
            panic!("a message")
        };
        assert_eq!(
            (
                message.role.as_known(),
                message.text.as_str(),
                message.origin.as_known()
            ),
            (Some(role), text.as_str(), Some(origin))
        );
    }
    let EntryKind::Reasoning(reasoning) = entry(&Item::Reasoning {
        text: "thought".into(),
        opaque: None,
    }) else {
        panic!("reasoning")
    };
    assert_eq!(reasoning.text, "thought");
    let EntryKind::ToolCall(call) = entry(&Item::ToolCall {
        id: "c1".into(),
        name: "read".into(),
        args: "{}".into(),
        opaque: None,
    }) else {
        panic!("a call")
    };
    assert_eq!(
        (call.id.as_str(), call.name.as_str(), call.args.as_str()),
        ("c1", "read", "{}")
    );
    let mut done = Done::ok("{\"ok\":true}");
    done.output_kind = OutputKind::Json;
    done.metadata = metadata;
    done.elapsed = Some(Duration::from_millis(123));
    done.is_error = true;
    done.presentation = Some(presentation);
    done.images = vec![Image {
        media_type: "image/png".into(),
        data: "base64".into(),
    }];
    let EntryKind::ToolResult(result) = entry(&Item::ToolResult {
        id: "c1".into(),
        output: done.text.clone().into(),
        output_kind: done.output_kind,
        metadata: done.metadata.clone(),
        elapsed: done.elapsed,
        is_error: done.is_error,
        presentation: done.presentation.clone(),
        synthetic: None,
        images: done.images.clone(),
    }) else {
        panic!("a result")
    };
    assert_eq!(result.id, "c1");
    carries(&result, &done);
    assert_eq!(
        serde_json::from_str::<ToolPresentation>(result.presentation_json.as_deref().unwrap())
            .unwrap(),
        done.presentation.unwrap()
    );
}

#[test]
fn message_cards_travel_as_attachments_and_browser_activity() {
    let attachments = format!(
        "{}{}\n</bruh-attachments>\nThese files were uploaded by the user.",
        crate::uploads::MARKER,
        serde_json::json!([
            {
                "attachment": {
                    "id": "0b4c3c8e-6f0e-4d8a-9a51-6f0a7d5f3e21",
                    "name": "a.png", "size": 3, "media_type": "image/png"
                },
                "path": "/private/uploads/image/data"
            },
            {
                "attachment": {
                    "id": "0b4c3c8e-6f0e-4d8a-9a51-6f0a7d5f3e22",
                    "name": "notes & plan.txt", "size": 1, "media_type": "text/plain"
                },
                "path": "/private/uploads/text/data"
            }
        ])
    );
    for (text, include_attachments, activity) in [
        ("", true, None),
        ("", false, Some(("root", 4))),
        ("it fails here", true, Some(("helper", 4))),
        ("", false, Some(("helper", 3))),
        ("text without cards", false, None),
    ] {
        let activity_block = activity.map_or_else(String::new, |(agent, total)| {
            format!(
                "\n\n<bruh-browser-activity>\n{}\n</bruh-browser-activity>\nThe user took control of your browser and did the above.",
                serde_json::json!({
                    "agent": agent,
                    "steps": [
                        {"t": 5, "kind": "click", "summary": "Clicked button \"Pay\""},
                        {"t": 9, "kind": "type", "summary": "Typed \"hello\""}
                    ],
                    "total": total
                })
            )
        });
        let source = Item::Message {
            role: Role::User,
            text: format!(
                "{text}{activity_block}{}",
                if include_attachments {
                    &attachments
                } else {
                    ""
                }
            ),
            origin: None,
            opaque: None,
        };
        let entry = wire(&item_to_entry(&source));
        let Some(EntryKind::Message(message)) = entry.kind.as_ref() else {
            panic!("missing message")
        };
        assert_eq!(message.text, text);
        assert_eq!(
            message.attachments.len(),
            if include_attachments { 2 } else { 0 }
        );
        if include_attachments {
            let attachments: Vec<_> = message
                .attachments
                .iter()
                .map(|a| (a.name.as_str(), a.media_type.as_str(), a.size))
                .collect();
            assert_eq!(
                attachments,
                [
                    ("a.png", "image/png", 3),
                    ("notes & plan.txt", "text/plain", 1)
                ]
            );
        }
        assert_eq!(message.browser_activity.is_set(), activity.is_some());
        if let Some((agent, total)) = activity {
            let sent = message.browser_activity.as_option().unwrap();
            assert_eq!((sent.agent.as_str(), sent.total), (agent, total));
            assert_eq!(sent.steps, ["Clicked button \"Pay\"", "Typed \"hello\""]);
        }
    }
}

#[test]
fn synthetic_repairs_keep_their_reason() {
    use bruh_core::item::Synthetic;
    for (reason, sent) in [
        (Synthetic::NeverRan, pb::SyntheticResultKind::NeverRan),
        (Synthetic::MayHaveRun, pb::SyntheticResultKind::MayHaveRun),
    ] {
        let item = Item::ToolResult {
            id: "interrupted".into(),
            output: "tool was interrupted".into(),
            output_kind: OutputKind::Text,
            metadata: ResultMetadata::default(),
            elapsed: None,
            is_error: true,
            presentation: None,
            synthetic: Some(reason),
            images: vec![],
        };
        let Some(EntryKind::ToolResult(result)) = wire(&item_to_entry(&item)).kind else {
            panic!("a result")
        };
        assert_eq!(
            (result.id.as_str(), result.output.as_str(), result.is_error),
            ("interrupted", "tool was interrupted", true)
        );
        assert_eq!(
            result.synthetic.map(|kind| kind.as_known()),
            Some(Some(sent))
        );
    }
}

#[test]
fn action_finished_keeps_typed_outcomes_errors_and_compacted_items() {
    let pending = PendingAction {
        id: 7,
        generation: 3,
        action: Action::Compact,
        running: true,
    };
    let introduced = vec![Item::assistant("summary")];
    let update = wire(&action_finished_to_proto(
        &pending,
        &Ok(Outcome::Compact(CompactionOutcome::Compacted {
            before: 900,
            after: 100,
            introduced: introduced.clone(),
        })),
        Duration::from_millis(77),
    ));
    let action = update.action.as_option().unwrap();
    assert_eq!((action.id, action.generation, action.running), (7, 3, true));
    assert_eq!(
        action.action.as_option().and_then(action_from_proto),
        Some(Action::Compact)
    );
    assert_eq!(update.elapsed_ms, 77);
    let Some(ActionResult::Compact(compact)) = &update.result else {
        panic!("missing compact result")
    };
    assert!(compact.compacted);
    assert_eq!((compact.before, compact.after), (900, 100));
    assert_eq!(
        compact.introduced,
        introduced.iter().map(item_to_entry).collect::<Vec<_>>()
    );
    let update = wire(&action_finished_to_proto(
        &pending,
        &Ok(Outcome::Compact(CompactionOutcome::NothingToCompact)),
        Duration::ZERO,
    ));
    assert!(matches!(&update.result, Some(ActionResult::Compact(compact)) if !compact.compacted));

    let update = wire(&action_finished_to_proto(
        &pending,
        &Ok(Outcome::Selection(Selection {
            settings: settings(),
            options: EffortOptions {
                levels: vec!["high".into()],
                default: Some("high".into()),
            },
            window: Some(128000),
        })),
        Duration::ZERO,
    ));
    let Some(ActionResult::Selection(selection)) = &update.result else {
        panic!("missing selection result")
    };
    assert_eq!(
        selection.settings.as_option(),
        Some(&settings_to_proto(&settings()))
    );
    assert_eq!(selection.context_window, Some(128000));
    assert_eq!(selection.levels, vec!["high"]);
    assert_eq!(selection.default_effort.as_deref(), Some("high"));

    let update = wire(&action_finished_to_proto(
        &pending,
        &Err("failed deliberately".into()),
        Duration::ZERO,
    ));
    assert!(
        matches!(&update.result, Some(ActionResult::Error(error)) if error == "failed deliberately")
    );
}

/// The running and ready counts an update carries.
fn tally(update: &pb::TaskUpdate) -> (u64, u64) {
    let tally = update.tally.as_option().cloned().unwrap_or_default();
    (tally.running, tally.ready)
}

/// The elapsed time a client records for the task: the update's own, else
/// its result's.
fn recorded(update: &pb::TaskUpdate) -> Option<u64> {
    update
        .elapsed_ms
        .or_else(|| update.result.as_option().and_then(|r| r.elapsed_ms))
}

fn task_state(state: TaskState) -> pb::TaskStateKind {
    match state {
        TaskState::Queued => pb::TaskStateKind::Queued,
        TaskState::Running => pb::TaskStateKind::Running,
        TaskState::Finished => pb::TaskStateKind::Finished,
        TaskState::Failed => pb::TaskStateKind::Failed,
        TaskState::Cancelled => pb::TaskStateKind::Cancelled,
    }
}

/// Whether `tasks` lists `listing`, field by field, arguments unclipped.
fn listed(tasks: &[pb::TaskInfo], listing: &[bruh_core::task::Listing]) -> bool {
    tasks.len() == listing.len()
        && tasks.iter().zip(listing).all(|(task, expected)| {
            task.id == expected.id
                && task.tool == expected.tool
                && task.args == expected.args
                && !task.args_clipped
                && task.state.as_known() == Some(task_state(expected.state))
                && task.elapsed_ms == expected.elapsed.as_millis() as u64
                && task.ready == expected.ready
        })
}

#[tokio::test(start_paused = true)]
async fn task_producer_results_keep_bodies_annotations_tallies_and_frozen_elapsed() {
    let mut success = Done::json(serde_json::json!({"stdout": "built successfully"}));
    success.metadata.notes = vec!["bounded output".into()];
    success.images = vec![Image {
        media_type: "image/png".into(),
        data: "base64".into(),
    }];
    success.presentation = Some(ToolPresentation::Diff(bruh_core::tool::Diff {
        added: 1,
        removed: 0,
        lines: vec![],
        path: Some("generated.rs".into()),
    }));
    let mut failure = Done::err("stderr: build failed\nexit 7");
    failure.output_kind = OutputKind::RawText;
    failure.metadata.computer = Some("workstation".into());

    for mut expected in [success, failure] {
        let tasks = bruh_core::task::Tasks::new();
        let activity = tasks.activity();
        let (tx, mut rx) = bruh_core::event::channel();
        tasks.report_to(tx);
        let (release, held) = tokio::sync::oneshot::channel();
        let id = tasks.spawn("bash", "build", async move { held.await.unwrap() });

        for expected_state in [TaskState::Queued, TaskState::Running] {
            let event = rx.recv().await.unwrap();
            let update = wire(&task_update_to_proto(&event, &activity).unwrap());
            assert!(!update.has_result);
            assert!(!update.result.is_set());
            assert_eq!(tally(&update), (1, 0));
            assert_eq!(recorded(&update), None);
            assert_eq!(
                (update.id, update.tool.as_str(), update.state.as_known()),
                (id, "bash", Some(task_state(expected_state)))
            );
        }

        tokio::time::advance(Duration::from_millis(456)).await;
        release.send(expected.clone()).unwrap();
        let event = rx.recv().await.unwrap();
        let update = wire(&task_update_to_proto(&event, &activity).unwrap());
        assert!(update.has_result);
        assert!(update.result.is_set());
        assert_eq!(update.is_error, expected.is_error);
        let expected_state = if expected.is_error {
            TaskState::Failed
        } else {
            TaskState::Finished
        };
        assert_eq!(tally(&update), (0, 1));
        assert_eq!(recorded(&update), Some(456));
        assert_eq!(
            (update.id, update.tool.as_str(), update.state.as_known()),
            (id, "bash", Some(task_state(expected_state)))
        );
        expected.elapsed = Some(Duration::from_millis(456));
        carries(update.result.as_option().unwrap(), &expected);

        // A later projection uses the completed duration, not time since acceptance.
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(activity.elapsed(id), expected.elapsed);
        assert_eq!(
            wire(&task_update_to_proto(&event, &activity).unwrap()),
            update
        );
        tasks.settled().await;
    }
}

#[test]
fn task_updates_preserve_result_absence_separately_from_an_empty_result() {
    let tasks = bruh_core::task::Tasks::new();
    for state in [
        TaskState::Queued,
        TaskState::Running,
        TaskState::Finished,
        TaskState::Failed,
        TaskState::Cancelled,
    ] {
        for result in [None, Some(Box::new(Done::default()))] {
            let has_result = result.is_some();
            let event = Event::Task {
                id: 12,
                tool: "bash".into(),
                state,
                result,
            };
            let update = wire(&task_update_to_proto(&event, &tasks.activity()).unwrap());
            assert_eq!(update.result.is_set(), has_result);
            assert_eq!(update.has_result, has_result);
            assert_eq!(tally(&update), (0, 0));
            assert_eq!(recorded(&update), None);
            assert_eq!(
                (update.id, update.tool.as_str(), update.state.as_known()),
                (12, "bash", Some(task_state(state)))
            );
            if has_result {
                carries(update.result.as_option().unwrap(), &Done::default());
            }
        }
    }
    assert_eq!(tally_from_proto(None), Tally::default());
    assert!(task_update_to_proto(&Event::TurnEnd, &tasks.activity()).is_none());
}

#[test]
fn task_lists_keep_the_newest_and_clip_long_arguments_on_a_char_boundary() {
    use bruh_core::task::Listing;
    let listing = |id: u64, args: String| Listing {
        id,
        tool: "bash".into(),
        args,
        state: if id.is_multiple_of(2) {
            TaskState::Running
        } else {
            TaskState::Cancelled
        },
        elapsed: Duration::from_millis(id * 10),
        ready: id == 3,
    };
    let few: Vec<_> = (1..=4)
        .map(|id| listing(id, format!("{{\"command\":\"job {id}\"}}")))
        .collect();
    let proto = wire(&task_list_to_proto(&few));
    assert_eq!(proto.omitted, 0);
    assert!(listed(&proto.tasks, &few));

    let many: Vec<_> = (1..=TASK_LIST_LIMIT as u64 + 5)
        .map(|id| listing(id, String::new()))
        .collect();
    let proto = wire(&task_list_to_proto(&many));
    assert_eq!(proto.omitted, 5);
    assert_eq!(proto.tasks.first().map(|task| task.id), Some(6));
    assert!(listed(&proto.tasks, &many[5..]));

    // A long script stays JSON, its source cut short and its options whole.
    let source = format!("{}é{}", "a".repeat(TASK_ARGS_LIMIT - 1), "b".repeat(10));
    let script = serde_json::json!({"source": source, "background": true}).to_string();
    let proto = task_list_to_proto(&[listing(1, script)]);
    assert!(proto.tasks[0].args_clipped);
    let args: serde_json::Value = serde_json::from_str(&wire(&proto).tasks[0].args).unwrap();
    assert_eq!(args["background"], true);
    // A multi-byte character straddles the bound: it is left out whole.
    let clipped = args["source"].as_str().unwrap();
    assert_eq!(clipped, format!("{}…", "a".repeat(TASK_ARGS_LIMIT - 1)));

    // Anything else is cut short whole, and says so the same way.
    let plain = format!("{}é{}", "a".repeat(TASK_ARGS_LIMIT - 1), "b".repeat(10));
    let proto = task_list_to_proto(&[listing(1, plain)]);
    assert!(proto.tasks[0].args_clipped);
    assert_eq!(
        proto.tasks[0].args,
        format!("{}…", "a".repeat(TASK_ARGS_LIMIT - 1))
    );
    let short = task_list_to_proto(&[listing(1, "{\"command\":\"ls\"}".into())]);
    assert!(!short.tasks[0].args_clipped);
}

#[test]
fn task_updates_carry_the_legacy_fields_beside_the_typed_result() {
    let tasks = bruh_core::task::Tasks::new();
    let mut expected = Done::err("exit 7");
    expected.elapsed = Some(Duration::from_millis(456));
    expected.presentation = Some(ToolPresentation::Diff(bruh_core::tool::Diff {
        added: 1,
        removed: 0,
        lines: vec![],
        path: None,
    }));
    let event = Event::Task {
        id: 12,
        tool: "bash".into(),
        state: TaskState::Failed,
        result: Some(Box::new(expected.clone())),
    };
    let update = wire(&task_update_to_proto(&event, &tasks.activity()).unwrap());
    assert!(update.has_result && update.is_error);
    assert_eq!(update.elapsed_ms, Some(456));
    let result = update.result.as_option().unwrap();
    assert_eq!(update.presentation_json, result.presentation_json);
    assert!(update.presentation_json.is_some());
    carries(result, &expected);
}

#[test]
fn agent_live_steps_carry_their_kind_and_details() {
    use bruh_agents::LiveStep;
    use pb::agent_live_step::Kind;
    let steps = [
        (LiveStep::AwaitingProvider, Kind::KIND_AWAITING_PROVIDER),
        (
            LiveStep::Retry {
                attempt: 2,
                max_retries: 6,
                delay: Duration::from_secs(15),
                error: "429 rate limited".into(),
            },
            Kind::KIND_RETRY,
        ),
        (LiveStep::Reasoning { bytes: 2048 }, Kind::KIND_REASONING),
        (LiveStep::Responding { bytes: 512 }, Kind::KIND_RESPONDING),
        (
            LiveStep::RunningTools { total: 3 },
            Kind::KIND_RUNNING_TOOLS,
        ),
        (
            LiveStep::Progress {
                purpose: "compacting".into(),
                completed: 50,
                total: 100,
            },
            Kind::KIND_PROGRESS,
        ),
        (LiveStep::CheckingStop, Kind::KIND_CHECKING_STOP),
    ];
    for (live_step, kind) in steps {
        let proto = wire(&pb::AgentStatus {
            name: "worker".into(),
            state: pb::AgentState::AGENT_STATE_RUNNING.into(),
            step_elapsed_ms: Some(4_000),
            live_step: live_step_to_proto(&live_step).into(),
            ..Default::default()
        });
        assert_eq!(proto.step_elapsed_ms, Some(4_000));
        let step = proto.live_step.as_option().expect("live step sent");
        assert_eq!(step.kind.as_known(), Some(kind));
        match live_step {
            LiveStep::Retry {
                attempt,
                max_retries,
                delay,
                error,
            } => {
                let retry = step.retry.as_option().unwrap();
                assert_eq!(
                    (
                        retry.attempt,
                        retry.max_retries,
                        retry.delay_ms,
                        &retry.error
                    ),
                    (attempt, max_retries, delay.as_millis() as u64, &error)
                );
            }
            LiveStep::Reasoning { bytes } | LiveStep::Responding { bytes } => {
                assert_eq!(step.stream_bytes, bytes as u64);
            }
            LiveStep::RunningTools { total } => {
                assert_eq!(step.running_tools as usize, total);
            }
            LiveStep::Progress {
                purpose,
                completed,
                total,
            } => {
                let progress = step.progress.as_option().unwrap();
                assert_eq!(
                    (&progress.purpose, progress.completed, progress.total),
                    (&purpose, completed as u64, total as u64)
                );
            }
            LiveStep::AwaitingProvider | LiveStep::CheckingStop => {}
        }
    }
}

#[test]
fn secret_state_reaches_the_wire_with_every_field() {
    use bruh_secrets::{
        ItemKind, OriginMatch, SecretApprovalInfo, SecretApprovalItemInfo, SecretLeaseInfo,
        SecretRequestInfo, SecretRequestKind, SecretState, SecretTarget, VaultStatus,
        VaultStatusInfo, VaultUnlockInfo,
    };

    let original = SecretState {
        vaults: vec![
            VaultStatusInfo {
                id: "bw".into(),
                kind: "bitwarden".into(),
                status: VaultStatus::Unlocked,
                second_factor: None,
            },
            VaultStatusInfo {
                id: "rbw".into(),
                kind: "rbw".into(),
                status: VaultStatus::Locked {
                    reason: "locked by user".into(),
                    can_unlock_interactive: true,
                },
                second_factor: None,
            },
            VaultStatusInfo {
                id: "broken".into(),
                kind: "bitwarden".into(),
                status: VaultStatus::Unavailable {
                    reason: "bw binary missing".into(),
                },
                second_factor: None,
            },
        ],
        pending_requests: vec![
            SecretRequestInfo {
                id: "req-browser".into(),
                created_at_ms: 1_700_000_000_001,
                request: SecretRequestKind::Approval(SecretApprovalInfo {
                    agent: "root".into(),
                    target: SecretTarget::Browser {
                        origin: "https://github.com".into(),
                        tls_verified: true,
                    },
                    items: vec![SecretApprovalItemInfo {
                        vault: "bw".into(),
                        item_id: "item-1".into(),
                        item_name: "GitHub".into(),
                        item_kind: ItemKind::Login,
                        folder: Some("Work".into()),
                        username: Some("alice@example.com".into()),
                        hosts: vec!["https://github.com".into()],
                        fields: vec!["username".into(), "password".into(), "totp".into()],
                        origin_match: OriginMatch::Matches,
                        warnings: vec![],
                    }],
                }),
            },
            SecretRequestInfo {
                id: "req-tool".into(),
                created_at_ms: 1_700_000_000_002,
                request: SecretRequestKind::Approval(SecretApprovalInfo {
                    agent: "scout".into(),
                    target: SecretTarget::Tool {
                        name: "bash".into(),
                        summary: "curl https://api.example.com".into(),
                    },
                    items: vec![
                        SecretApprovalItemInfo {
                            vault: "bw".into(),
                            item_id: "item-2".into(),
                            item_name: "Card".into(),
                            item_kind: ItemKind::Card,
                            folder: None,
                            username: None,
                            hosts: vec![],
                            fields: vec!["card_number".into()],
                            origin_match: OriginMatch::ExternalTool,
                            warnings: vec!["External tool receives plaintext.".into()],
                        },
                        SecretApprovalItemInfo {
                            vault: "bw".into(),
                            item_id: "item-3".into(),
                            item_name: "Identity".into(),
                            item_kind: ItemKind::Identity,
                            folder: Some("".into()),
                            username: None,
                            hosts: vec!["http://local.test".into()],
                            fields: vec!["notes".into()],
                            origin_match: OriginMatch::InsecureHttp,
                            warnings: vec!["Target page uses unencrypted HTTP.".into()],
                        },
                        SecretApprovalItemInfo {
                            vault: "bw".into(),
                            item_id: "item-4".into(),
                            item_name: "Note".into(),
                            item_kind: ItemKind::Note,
                            folder: None,
                            username: None,
                            hosts: vec![],
                            fields: vec!["notes".into()],
                            origin_match: OriginMatch::NoSavedUris,
                            warnings: vec![],
                        },
                        SecretApprovalItemInfo {
                            vault: "bw".into(),
                            item_id: "item-5".into(),
                            item_name: "Other".into(),
                            item_kind: ItemKind::Other,
                            folder: None,
                            username: None,
                            hosts: vec!["https://other.test".into()],
                            fields: vec!["field.0".into()],
                            origin_match: OriginMatch::Mismatch,
                            warnings: vec!["Origin mismatch".into()],
                        },
                    ],
                }),
            },
            SecretRequestInfo {
                id: "req-elicit".into(),
                created_at_ms: 1_700_000_000_003,
                request: SecretRequestKind::Approval(SecretApprovalInfo {
                    agent: "root".into(),
                    target: SecretTarget::Elicitation {
                        server: "acme".into(),
                        message: "Provide API token".into(),
                    },
                    items: vec![],
                }),
            },
            SecretRequestInfo {
                id: "req-unlock".into(),
                created_at_ms: 1_700_000_000_004,
                request: SecretRequestKind::Unlock(VaultUnlockInfo {
                    agent: "root".into(),
                    vault: "rbw".into(),
                    reason: "Need credentials".into(),
                }),
            },
        ],
        active_leases: vec![SecretLeaseInfo {
            id: "lease-1".into(),
            agent: "root".into(),
            vault: "bw".into(),
            item_id: "item-1".into(),
            item_name: "GitHub".into(),
            target_label: "Browser · https://github.com".into(),
            fields: vec!["password".into(), "username".into()],
            expires_in_secs: 287,
        }],
        default_ttl_secs: Some(600),
    };

    let proto = wire(&secret_state_to_proto(&original));

    use pb::secret_request_info::Kind as Request;
    use pb::secret_target_info::Kind as Target;
    let vaults: Vec<_> = proto
        .vaults
        .iter()
        .map(|v| {
            (
                v.id.as_str(),
                v.kind.as_str(),
                v.state.as_known(),
                v.reason.as_str(),
                v.can_unlock_interactive,
            )
        })
        .collect();
    assert_eq!(
        vaults,
        [
            (
                "bw",
                "bitwarden",
                Some(pb::VaultState::VAULT_STATE_UNLOCKED),
                "",
                false
            ),
            (
                "rbw",
                "rbw",
                Some(pb::VaultState::VAULT_STATE_LOCKED),
                "locked by user",
                true
            ),
            (
                "broken",
                "bitwarden",
                Some(pb::VaultState::VAULT_STATE_UNAVAILABLE),
                "bw binary missing",
                false
            ),
        ]
    );

    assert_eq!(
        proto.pending_requests.len(),
        original.pending_requests.len()
    );
    for (sent, request) in proto
        .pending_requests
        .iter()
        .zip(&original.pending_requests)
    {
        assert_eq!(sent.id, request.id);
        assert_eq!(sent.created_at_ms, request.created_at_ms);
        match (sent.kind.as_ref().unwrap(), &request.request) {
            (Request::Approval(sent), SecretRequestKind::Approval(info)) => {
                assert_eq!(sent.agent, info.agent);
                match (
                    sent.target
                        .as_option()
                        .and_then(|t| t.kind.as_ref())
                        .unwrap(),
                    &info.target,
                ) {
                    (
                        Target::Browser(sent),
                        SecretTarget::Browser {
                            origin,
                            tls_verified,
                        },
                    ) => {
                        assert_eq!(&sent.origin, origin);
                        assert_eq!(&sent.tls_verified, tls_verified);
                    }
                    (Target::Tool(sent), SecretTarget::Tool { name, summary }) => {
                        assert_eq!(&sent.name, name);
                        assert_eq!(&sent.summary, summary);
                    }
                    (Target::Elicitation(sent), SecretTarget::Elicitation { server, message }) => {
                        assert_eq!(&sent.server, server);
                        assert_eq!(&sent.message, message);
                    }
                    (sent, target) => panic!("{target:?} went out as {sent:?}"),
                }
                assert_eq!(sent.items.len(), info.items.len());
                for (sent, item) in sent.items.iter().zip(&info.items) {
                    assert_eq!(sent.vault, item.vault);
                    assert_eq!(sent.item_id, item.item_id);
                    assert_eq!(sent.item_name, item.item_name);
                    assert_eq!(
                        sent.item_kind.as_known(),
                        Some(match item.item_kind {
                            ItemKind::Login => pb::SecretItemKind::SECRET_ITEM_KIND_LOGIN,
                            ItemKind::Card => pb::SecretItemKind::SECRET_ITEM_KIND_CARD,
                            ItemKind::Identity => pb::SecretItemKind::SECRET_ITEM_KIND_IDENTITY,
                            ItemKind::Note => pb::SecretItemKind::SECRET_ITEM_KIND_NOTE,
                            ItemKind::Other => pb::SecretItemKind::SECRET_ITEM_KIND_OTHER,
                        })
                    );
                    assert_eq!(sent.folder, item.folder);
                    assert_eq!(sent.username, item.username);
                    assert_eq!(sent.hosts, item.hosts);
                    assert_eq!(sent.fields, item.fields);
                    use pb::SecretOriginMatch as M;
                    assert_eq!(
                        sent.origin_match.as_known(),
                        Some(match item.origin_match {
                            OriginMatch::Matches => M::SECRET_ORIGIN_MATCH_MATCHES,
                            OriginMatch::Mismatch => M::SECRET_ORIGIN_MATCH_MISMATCH,
                            OriginMatch::NoSavedUris => M::SECRET_ORIGIN_MATCH_NO_SAVED_URIS,
                            OriginMatch::InsecureHttp => M::SECRET_ORIGIN_MATCH_INSECURE_HTTP,
                            OriginMatch::ExternalTool => M::SECRET_ORIGIN_MATCH_EXTERNAL_TOOL,
                        })
                    );
                    assert_eq!(sent.warnings, item.warnings);
                }
            }
            (Request::Unlock(sent), SecretRequestKind::Unlock(info)) => {
                assert_eq!(sent.agent, info.agent);
                assert_eq!(sent.vault, info.vault);
                assert_eq!(sent.reason, info.reason);
            }
            (sent, request) => panic!("{request:?} went out as {sent:?}"),
        }
    }
    // Every kind of target and item, and both kinds of request, were sent.
    assert!(
        proto
            .pending_requests
            .iter()
            .any(|r| matches!(r.kind, Some(Request::Unlock(_))))
    );

    let leases: Vec<_> = proto
        .active_leases
        .iter()
        .map(|l| {
            (
                l.id.as_str(),
                l.agent.as_str(),
                l.vault.as_str(),
                l.item_id.as_str(),
                l.item_name.as_str(),
                l.target_label.as_str(),
                l.fields.clone(),
                l.expires_in_secs,
            )
        })
        .collect();
    assert_eq!(
        leases,
        [(
            "lease-1",
            "root",
            "bw",
            "item-1",
            "GitHub",
            "Browser · https://github.com",
            vec!["password".to_string(), "username".to_string()],
            287
        )]
    );
    assert_eq!(proto.default_ttl_secs, Some(600));
}

#[test]
fn browser_statuses_reach_the_wire_and_control_is_the_humans_only_when_said() {
    use bruh_browser::live::{Status, Tab};
    let status = Status {
        agent: "lead".into(),
        running: true,
        headless: false,
        viewport: (1280, 800),
        tabs: vec![Tab {
            id: "tab-1".into(),
            url: "https://shop.test/".into(),
            title: "Shop".into(),
        }],
        active_tab: Some("tab-1".into()),
        human: true,
        private_mode: true,
        recorded_steps: 3,
        webrtc: false,
    };
    let sent = wire(&browser_status_to_proto(status));
    assert_eq!(
        (
            sent.agent.as_str(),
            sent.running,
            sent.headless,
            (sent.viewport_width, sent.viewport_height),
            sent.active_tab.as_str(),
            sent.control.as_known(),
            sent.private_mode,
            sent.recorded_steps,
            sent.webrtc,
        ),
        (
            "lead",
            true,
            false,
            (1280, 800),
            "tab-1",
            Some(pb::BrowserControl::BROWSER_CONTROL_HUMAN),
            true,
            3,
            false,
        )
    );
    let tabs: Vec<_> = sent
        .tabs
        .iter()
        .map(|t| (t.id.as_str(), t.url.as_str(), t.title.as_str()))
        .collect();
    assert_eq!(tabs, [("tab-1", "https://shop.test/", "Shop")]);
    // Nothing running: no active tab, and the agent drives.
    let idle = wire(&browser_status_to_proto(Status {
        agent: "root".into(),
        ..Default::default()
    }));
    assert_eq!(
        (
            idle.active_tab.as_str(),
            idle.control.as_known(),
            idle.running
        ),
        ("", Some(pb::BrowserControl::BROWSER_CONTROL_AGENT), false)
    );
}

#[test]
fn every_browser_input_survives_the_wire_as_the_server_reads_it() {
    use bruh_browser::live::{Input, Pointer};
    use pb::browser_input_event::Kind;
    let pointer = |r#type: pb::browser_pointer::Type, x, y, button| {
        Kind::Pointer(Box::new(pb::BrowserPointer {
            r#type: r#type.into(),
            x,
            y,
            button,
            ..Default::default()
        }))
    };
    let key = |r#type: pb::browser_key::Type, key: &str| {
        Kind::Key(Box::new(pb::BrowserKey {
            r#type: r#type.into(),
            key: key.into(),
            ..Default::default()
        }))
    };
    let new_tab = |url: &str| {
        Kind::NewTab(Box::new(pb::BrowserNewTab {
            url: url.into(),
            ..Default::default()
        }))
    };
    let history = |h: pb::BrowserHistory| Kind::History(h.into());
    use pb::browser_key::Type as KeyType;
    use pb::browser_pointer::Type as PointerType;
    let events = [
        (
            pointer(PointerType::TYPE_MOVE, 1.5, 2.0, 0),
            Input::Pointer {
                kind: Pointer::Move,
                x: 1.5,
                y: 2.0,
                button: 0,
            },
        ),
        (
            pointer(PointerType::TYPE_DOWN, 10.0, 20.0, 2),
            Input::Pointer {
                kind: Pointer::Down,
                x: 10.0,
                y: 20.0,
                button: 2,
            },
        ),
        (
            pointer(PointerType::TYPE_UP, 10.0, 20.0, 1),
            Input::Pointer {
                kind: Pointer::Up,
                x: 10.0,
                y: 20.0,
                button: 1,
            },
        ),
        (
            Kind::Wheel(Box::new(pb::BrowserWheel {
                x: 3.0,
                y: 4.0,
                delta_x: -5.0,
                delta_y: 100.0,
                ..Default::default()
            })),
            Input::Wheel {
                x: 3.0,
                y: 4.0,
                delta_x: -5.0,
                delta_y: 100.0,
            },
        ),
        (
            key(KeyType::TYPE_DOWN, "Enter"),
            Input::Key {
                down: true,
                key: "Enter".into(),
            },
        ),
        (
            key(KeyType::TYPE_UP, "a"),
            Input::Key {
                down: false,
                key: "a".into(),
            },
        ),
        (Kind::Text("héllo".into()), Input::Text("héllo".into())),
        (
            Kind::Navigate("shop.test".into()),
            Input::Navigate("shop.test".into()),
        ),
        (
            history(pb::BrowserHistory::BROWSER_HISTORY_BACK),
            Input::Back,
        ),
        (
            history(pb::BrowserHistory::BROWSER_HISTORY_FORWARD),
            Input::Forward,
        ),
        (
            history(pb::BrowserHistory::BROWSER_HISTORY_RELOAD),
            Input::Reload,
        ),
        (
            Kind::SelectTab("tab-2".into()),
            Input::SelectTab("tab-2".into()),
        ),
        (
            new_tab("https://example.test/"),
            Input::NewTab(Some("https://example.test/".into())),
        ),
        // A blank tab has no URL to go to, which the browser reads as blank.
        (new_tab(""), Input::NewTab(Some(String::new()))),
        (
            Kind::CloseTab("tab-2".into()),
            Input::CloseTab("tab-2".into()),
        ),
    ];
    for (kind, input) in events {
        let event = wire(&pb::BrowserInputEvent {
            kind: Some(kind),
            ..Default::default()
        });
        let read = crate::rpc::browser_input(event.kind.unwrap()).unwrap();
        assert_eq!(read, Some(input));
    }
}

/// A result with effects, as the server makes its entry and the attached
/// terminal reads it back over binary gRPC: the effects travel typed, beside a
/// presentation that no longer repeats them, and come back where core keeps them.
#[test]
fn a_results_effects_cross_the_wire_typed_and_come_back_where_core_keeps_them() {
    for (fixture, kinds) in [
        (
            include_str!("../../core/src/fixtures/commit-presentation.json"),
            vec![
                pb::Commit::TYPE_URL,
                pb::Commit::TYPE_URL,
                pb::Push::TYPE_URL,
            ],
        ),
        (
            include_str!("../../core/src/fixtures/test-report-presentation.json"),
            vec![pb::TestReport::TYPE_URL],
        ),
    ] {
        let presentation: ToolPresentation = serde_json::from_str(fixture).unwrap();
        let item = Item::ToolResult {
            id: "c1".into(),
            output: "done".into(),
            output_kind: OutputKind::Text,
            metadata: ResultMetadata::default(),
            elapsed: None,
            is_error: false,
            presentation: Some(presentation),
            synthetic: None,
            images: Vec::new(),
        };
        let entry = wire(&item_to_entry(&item));
        let Some(EntryKind::ToolResult(result)) = &entry.kind else {
            panic!("{entry:?}")
        };
        let types: Vec<&str> = result.effects.iter().map(|e| e.type_url.as_str()).collect();
        assert_eq!(types, kinds);
        let rest: serde_json::Value =
            serde_json::from_str(result.presentation_json.as_deref().unwrap()).unwrap();
        for key in ["commits", "pushes", "tests"] {
            assert!(rest.get(key).is_none(), "{key} repeated in {rest}");
        }
        assert_eq!(result.output, "done");
    }
}

/// A task's legacy presentation is its result's: the effects ride typed in
/// `result`, not again in the JSON beside it.
#[test]
fn a_task_update_says_its_effects_once() {
    let tasks = bruh_core::task::Tasks::new();
    let mut done = Done::ok("");
    done.presentation = Some(
        serde_json::from_str(include_str!(
            "../../core/src/fixtures/commit-presentation.json"
        ))
        .unwrap(),
    );
    let event = Event::Task {
        id: 3,
        tool: "bash".into(),
        state: TaskState::Finished,
        result: Some(Box::new(done.clone())),
    };
    let update = wire(&task_update_to_proto(&event, &tasks.activity()).unwrap());
    let result = update.result.as_option().unwrap();
    assert_eq!(result.effects.len(), 3);
    assert_eq!(update.presentation_json, result.presentation_json);
    let legacy: serde_json::Value =
        serde_json::from_str(update.presentation_json.as_deref().unwrap()).unwrap();
    assert!(
        legacy.get("commits").is_none() && legacy.get("pushes").is_none(),
        "{legacy}"
    );
    carries(result, &done);
}
