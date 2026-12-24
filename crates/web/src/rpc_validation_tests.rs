//! Local-authority validation through the generated client and a real Unix socket.

use super::*;
use bruh_core::action::Action;
use connectrpc::ErrorCode;

const PROVIDER_TYPE_ERROR: &str =
    "provider type must be nonempty ASCII letters, digits, underscores or hyphens";
const PROVIDER_NAME_ERROR: &str =
    "provider name must be nonempty ASCII letters, digits, underscores or hyphens";

fn malformed_providers() -> Vec<(&'static str, pb::ProviderIdentity, &'static str)> {
    [
        ("empty identity", "", "", PROVIDER_TYPE_ERROR),
        ("missing type", "", "default", PROVIDER_TYPE_ERROR),
        ("missing name", "mock", "", PROVIDER_NAME_ERROR),
        ("invalid type", "mock/extra", "default", PROVIDER_TYPE_ERROR),
        ("invalid name", "mock", "../bad", PROVIDER_NAME_ERROR),
        ("non-ASCII type", "møck", "default", PROVIDER_TYPE_ERROR),
        ("non-ASCII name", "mock", "界", PROVIDER_NAME_ERROR),
        ("whitespace name", "mock", "with space", PROVIDER_NAME_ERROR),
    ]
    .into_iter()
    .map(|(case, kind, name, message)| {
        (
            case,
            pb::ProviderIdentity {
                r#type: kind.into(),
                name: name.into(),
                ..Default::default()
            },
            message,
        )
    })
    .collect()
}

fn session_files(server: &Server) -> Vec<std::path::PathBuf> {
    let mut files: Vec<_> = std::fs::read_dir(&server.options.directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn socket_creation_rejects_malformed_options_and_cwd_before_construction() {
    let (dir, server, factory) = fixture();
    let hosted = Hosted::start(&server, &dir.path().join("run/create-validation.sock"));
    let mut options_cases = vec![(
        "unknown profile".to_string(),
        pb::ConversationOptions {
            profile: 999i32.into(),
            ..Default::default()
        },
        "Unknown conversation profile",
    )];
    for (case, provider, message) in malformed_providers() {
        options_cases.push((
            case.into(),
            pb::ConversationOptions {
                provider: provider.into(),
                ..Default::default()
            },
            message,
        ));
    }
    for (case, value) in [
        ("oversized model", "x".repeat(257)),
        ("model byte bound", format!("{}x", "é".repeat(128))),
    ] {
        options_cases.push((
            case.into(),
            pb::ConversationOptions {
                model: value,
                ..Default::default()
            },
            "model is too long",
        ));
    }
    for (case, value) in [
        ("oversized effort", "x".repeat(65)),
        ("effort byte bound", format!("{}x", "é".repeat(32))),
    ] {
        options_cases.push((
            case.into(),
            pb::ConversationOptions {
                effort: value,
                ..Default::default()
            },
            "effort is too long",
        ));
    }
    for (case, value) in [
        ("oversized browser profile", "x".repeat(4097)),
        (
            "browser profile byte bound",
            format!("{}x", "é".repeat(2048)),
        ),
    ] {
        options_cases.push((
            case.into(),
            pb::ConversationOptions {
                browser_profile: value,
                ..Default::default()
            },
            "browser profile is too long",
        ));
    }
    let mut cases: Vec<_> = options_cases
        .into_iter()
        .map(|(case, options, message)| {
            (
                case,
                pb::CreateConversationRequest {
                    options: options.into(),
                    ..Default::default()
                },
                ErrorCode::InvalidArgument,
                message.to_string(),
            )
        })
        .collect();
    let file = dir.path().join("not-a-directory");
    std::fs::write(&file, "regular file").unwrap();
    for (case, cwd) in [
        // This relative directory exists: the absolute-path check, not just
        // is_dir(), must reject it.
        ("relative directory", ".".to_string()),
        (
            "nonexistent directory",
            dir.path().join("missing-project").display().to_string(),
        ),
        ("regular file", file.display().to_string()),
    ] {
        cases.push((
            case.into(),
            pb::CreateConversationRequest {
                cwd: cwd.clone(),
                ..Default::default()
            },
            ErrorCode::FailedPrecondition,
            format!("{cwd} is not a directory"),
        ));
    }
    cases.extend([
        (
            "oversized cwd".into(),
            pb::CreateConversationRequest {
                cwd: "x".repeat(4097),
                ..Default::default()
            },
            ErrorCode::InvalidArgument,
            "cwd is too long".into(),
        ),
        (
            "oversized path".into(),
            pb::CreateConversationRequest {
                path: Some("x".repeat(4097)),
                ..Default::default()
            },
            ErrorCode::InvalidArgument,
            "path is too long".into(),
        ),
        (
            "empty journal path".into(),
            pb::CreateConversationRequest {
                path: Some(String::new()),
                ..Default::default()
            },
            ErrorCode::InvalidArgument,
            "Choose either a journal path or a working directory".into(),
        ),
        (
            "cwd and journal path".into(),
            pb::CreateConversationRequest {
                cwd: dir.path().display().to_string(),
                path: Some(
                    server
                        .options
                        .directory
                        .join("unused.jsonl")
                        .display()
                        .to_string(),
                ),
                ..Default::default()
            },
            ErrorCode::InvalidArgument,
            "Choose either a journal path or a working directory".into(),
        ),
    ]);
    assert!(session_files(&server).is_empty());
    for (case, request, code, message) in cases {
        let error = hosted
            .client
            .create_conversation(request)
            .await
            .unwrap_err();
        assert_eq!(error.code, code, "{case}");
        assert_eq!(error.message.as_deref(), Some(message.as_str()), "{case}");
        assert_eq!(factory.builds.load(Ordering::SeqCst), 0, "{case}");
        assert!(factory.native.lock().unwrap().is_empty(), "{case}");
        assert!(
            session_files(&server).is_empty(),
            "{case}: created journal or sidecar"
        );
    }

    // Missing provider/options are legal, and each byte bound is inclusive.
    // The mock accepts the boundary model/effort so construction is observable.
    let model = "é".repeat(128);
    let effort = "é".repeat(32);
    factory.script.lock().unwrap()["models"] = json!([model]);
    factory.script.lock().unwrap()["efforts"] = json!([effort]);
    let boundary_options = pb::ConversationOptions {
        profile: pb::ConversationProfile::Terminal.into(),
        provider: crate::provider_identity::to_proto(&ProviderId::default_instance("mock")).into(),
        model,
        effort,
        browser_profile: "é".repeat(2048),
        ..Default::default()
    };
    for options in [
        None,
        Some(pb::ConversationOptions::default()),
        Some(boundary_options),
    ] {
        let created = hosted
            .client
            .create_conversation(pb::CreateConversationRequest {
                cwd: dir.path().display().to_string(),
                options: options.clone().into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert!(server.hub.live(&created.id).is_some());
        assert_eq!(
            factory.native.lock().unwrap().last(),
            Some(&options.unwrap_or_default())
        );
    }
    assert_eq!(factory.builds.load(Ordering::SeqCst), 3);
    hosted.finish(&server).await;
}

fn effort_observation() -> pb::ObservedEffortOptions {
    pb::ObservedEffortOptions {
        provider: crate::provider_identity::to_proto(&ProviderId::default_instance("mock")).into(),
        model: "mock-1".into(),
        levels: vec!["observed-default".into(), "observed-next".into()],
        default_effort: Some("observed-default".into()),
        ..Default::default()
    }
}

fn malformed_observations() -> Vec<(String, pb::ObservedEffortOptions, &'static str)> {
    let mut cases = vec![(
        "missing provider".into(),
        pb::ObservedEffortOptions {
            provider: Default::default(),
            ..effort_observation()
        },
        "Provider type and name are required",
    )];
    for (case, provider, message) in malformed_providers() {
        cases.push((
            case.into(),
            pb::ObservedEffortOptions {
                provider: provider.into(),
                ..effort_observation()
            },
            message,
        ));
    }
    for (case, model) in [
        ("oversized model", "x".repeat(257)),
        ("model byte bound", format!("{}x", "é".repeat(128))),
    ] {
        cases.push((
            case.into(),
            pb::ObservedEffortOptions {
                model,
                ..effort_observation()
            },
            "model is too long",
        ));
    }
    cases.push((
        "too many levels".into(),
        pb::ObservedEffortOptions {
            levels: (0..65).map(|index| format!("level-{index}")).collect(),
            ..effort_observation()
        },
        "Too many reasoning effort levels",
    ));
    for (case, level) in [
        ("oversized level", "x".repeat(65)),
        ("level byte bound", format!("{}x", "é".repeat(32))),
    ] {
        cases.push((
            case.into(),
            pb::ObservedEffortOptions {
                // An invalid later member must reject the entire catalog.
                levels: vec!["valid-first".into(), level],
                ..effort_observation()
            },
            "effort is too long",
        ));
    }
    for (case, default) in [
        ("oversized default", "x".repeat(65)),
        ("default byte bound", format!("{}x", "é".repeat(32))),
    ] {
        cases.push((
            case.into(),
            pb::ObservedEffortOptions {
                default_effort: Some(default),
                ..effort_observation()
            },
            "default effort is too long",
        ));
    }
    cases
}

#[tokio::test]
async fn socket_invalid_effort_observations_do_not_open_or_mutate_conversations() {
    let (dir, server, factory) = fixture();
    let hosted = Hosted::start(&server, &dir.path().join("run/effort-validation.sock"));
    let unopened_id = "unopened-effort";
    let unopened_path = server.path(unopened_id).unwrap();
    drop(
        server
            .store
            .create(
                &unopened_path,
                &bruh_core::session::Meta {
                    provider: ProviderId::default_instance("mock"),
                    model: "mock-1".into(),
                    cwd: dir.path().display().to_string(),
                },
            )
            .unwrap(),
    );
    let journal_before = std::fs::read(&unopened_path).unwrap();
    let files_before = session_files(&server);
    // A real unopened journal ensures opening ahead of validation is detected
    // by the factory counter, even if the RPC still returns the right error.
    for id in ["missing", unopened_id] {
        for (case, observation, message) in malformed_observations() {
            for combined in [false, true] {
                let error = hosted
                    .client
                    .run_action(pb::RunActionRequest {
                        conversation_id: id.into(),
                        human_input: combined,
                        action: combined
                            .then(|| crate::proto_conv::action_to_proto(&Action::InspectName))
                            .into(),
                        observe_effort_options: observation.clone().into(),
                        ..Default::default()
                    })
                    .await
                    .unwrap_err();
                assert_eq!(
                    error.code,
                    ErrorCode::InvalidArgument,
                    "{id}: {case}, combined={combined}"
                );
                assert_eq!(
                    error.message.as_deref(),
                    Some(message),
                    "{id}: {case}, combined={combined}"
                );
                assert_eq!(factory.builds.load(Ordering::SeqCst), 0, "{id}: {case}");
                assert!(factory.native.lock().unwrap().is_empty(), "{id}: {case}");
                assert!(server.hub.live(id).is_none(), "{id}: {case}");
                assert_eq!(session_files(&server), files_before, "{id}: {case}");
                assert_eq!(
                    std::fs::read(&unopened_path).unwrap(),
                    journal_before,
                    "{id}: {case}"
                );
            }
        }
    }

    factory.agents_enabled.store(true, Ordering::SeqCst);
    let (id, _watch, initial) = opened(&hosted.client).await;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "hold the atomic observation boundary".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.started().await;
    let conversation = server.hub.live(&id).unwrap();
    let model = conversation.watch().0.inbox.settings.model.clone();
    let mut observation = effort_observation();
    observation.model = model.clone();
    hosted
        .client
        .run_action(pb::RunActionRequest {
            conversation_id: id.clone(),
            observe_effort_options: observation.clone().into(),
            action: crate::proto_conv::action_to_proto(&Action::CycleEffort).into(),
            generation: Some(initial.inbox.generation),
            ..Default::default()
        })
        .await
        .unwrap();
    let before = conversation.watch().0.inbox.unwrap();
    assert_eq!(before.actions.len(), 1, "positive queued-action control");
    assert_eq!(
        before.desired.settings.effort.as_deref(),
        Some("observed-next")
    );
    assert!(before.desired.effort_pending);
    let agents_changed = conversation.agents().unwrap().subscribe();
    for (case, mut observation, message) in malformed_observations() {
        if !case.contains("model") {
            observation.model = model.clone();
        }
        for combined in [false, true] {
            let error = hosted
                .client
                .run_action(pb::RunActionRequest {
                    conversation_id: id.clone(),
                    human_input: combined,
                    action: combined
                        .then(|| crate::proto_conv::action_to_proto(&Action::InspectName))
                        .into(),
                    generation: Some(initial.inbox.generation),
                    observe_effort_options: observation.clone().into(),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert_eq!(
                error.code,
                ErrorCode::InvalidArgument,
                "{case}, combined={combined}"
            );
            assert_eq!(
                error.message.as_deref(),
                Some(message),
                "{case}, combined={combined}"
            );
            assert_eq!(
                conversation.watch().0.inbox.as_option(),
                Some(&before),
                "{case}, combined={combined}"
            );
            assert_eq!(factory.builds.load(Ordering::SeqCst), 1, "{case}");
            assert_eq!(factory.held.release.available_permits(), 0, "{case}");
            assert!(
                !agents_changed.has_changed().unwrap(),
                "{case}, combined={combined}: rejected human input touched Agents"
            );
        }
    }

    // Accepted catalogs must actually change the held desired projection. This
    // also proves the failed requests were not merely ignored by the fixture.
    observation.levels = vec!["accepted-default".into(), "accepted-next".into()];
    observation.default_effort = Some("accepted-default".into());
    hosted
        .client
        .run_action(pb::RunActionRequest {
            conversation_id: id.clone(),
            human_input: true,
            observe_effort_options: observation.into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        agents_changed.has_changed().unwrap(),
        "positive control: accepted human input must notify Agents subscribers"
    );
    let accepted = conversation.watch().0.inbox.unwrap();
    assert_eq!(accepted.actions, before.actions);
    assert_eq!(accepted.settings, before.settings);
    assert_eq!(
        accepted.desired.settings.effort.as_deref(),
        Some("accepted-next")
    );
    hosted.finish(&server).await;
}

#[tokio::test]
async fn socket_effort_observation_accepts_inclusive_byte_and_catalog_bounds() {
    let (dir, server, _factory) = fixture();
    let hosted = Hosted::start(&server, &dir.path().join("run/effort-bounds.sock"));
    let (id, _watch, _) = opened(&hosted.client).await;
    let boundary_level = "é".repeat(32);
    let mut levels: Vec<_> = (0..63).map(|index| format!("level-{index}")).collect();
    levels.push(boundary_level.clone());
    for observation in [
        pb::ObservedEffortOptions {
            provider: pb::ProviderIdentity {
                r#type: "Type_1".into(),
                name: "Account-2".into(),
                ..Default::default()
            }
            .into(),
            model: "é".repeat(128),
            levels,
            default_effort: Some(boundary_level),
            ..Default::default()
        },
        pb::ObservedEffortOptions {
            levels: vec![],
            default_effort: None,
            ..effort_observation()
        },
    ] {
        let response = hosted
            .client
            .run_action(pb::RunActionRequest {
                conversation_id: id.clone(),
                observe_effort_options: observation.into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert!(response.action_id.is_none());
    }
    hosted.finish(&server).await;
}
