use super::*;
use crate::{LocalStore, migration};
use bruh_core::provider::ProviderId;
use bruh_core::{Item, Opaque, Usage};
use std::time::{Duration, UNIX_EPOCH};

fn meta(project: &str) -> Meta {
    Meta {
        provider: ProviderId::new("fixture", "default"),
        model: "model".into(),
        cwd: project.into(),
    }
}

#[test]
fn jsonl_is_database_free_durable_and_readable_by_both_backends() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(dir.path()).unwrap();
    let path = dir.path().join("sessions/one.jsonl");
    let mut writer = store.create(&path, &meta("project")).unwrap();
    writer.append(&Item::user("old")).unwrap();
    writer
        .append_usage(&Usage {
            input: 9,
            ..Default::default()
        })
        .unwrap();
    writer.append_compaction(&[Item::user("summary")]).unwrap();
    let tail = Item::Reasoning {
        text: "kept".into(),
        opaque: Some(Opaque::new(
            "fixture",
            "model",
            serde_json::json!({"value":"opaque"}),
        )),
    };
    writer.append(&tail).unwrap();
    let loaded = store.load(&path).unwrap();
    assert_eq!(loaded.items, [Item::user("summary"), tail]);
    assert_eq!(loaded.usage.len(), 1);
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        1
    );
    assert!(
        store
            .rename(&path, 0, Some("name"))
            .unwrap_err()
            .to_string()
            .contains("--storage sqlite-jsonl")
    );
    assert!(store.rename(&path, 0, None).is_err());
    assert_eq!(store.metadata(&path).unwrap().revision, 0);
    assert!(!dir.path().join("state.sqlite").exists());
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "extra metadata files created"
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("sessions"))
            .unwrap()
            .count(),
        1
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    drop(writer);
    let sql = LocalStore::new(dir.path()).unwrap();
    assert!(sql.reconcile().unwrap().is_empty());
    assert_eq!(sql.load(&path).unwrap().items, loaded.items);
    sql.open(&path)
        .unwrap()
        .append(&Item::assistant("sqlite appended"))
        .unwrap();
    assert_eq!(store.load(&path).unwrap().items.len(), 3);
}

#[test]
fn both_backends_preserve_same_kind_instances_when_listing_filtering_and_reopening() {
    use bruh_core::session::{AuxiliaryCall, AuxiliaryOutcome};

    for sqlite in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let backend = || -> Box<dyn SessionStore> {
            if sqlite {
                Box::new(LocalStore::new(dir.path()).unwrap())
            } else {
                Box::new(JsonlStore::new(dir.path()).unwrap())
            }
        };
        let store = backend();
        let mut expected = Vec::new();
        for (name, project) in [
            ("default", "shared"),
            ("secondary", "shared"),
            ("other", "other"),
        ] {
            let path = dir.path().join(format!("sessions/{name}.jsonl"));
            let mut meta = meta(project);
            meta.provider = ProviderId::new("fixture", name);
            let mut writer = store.create(&path, &meta).unwrap();
            writer
                .append(&Item::Reasoning {
                    text: "same adapter wire provenance".into(),
                    opaque: Some(Opaque::new(
                        "fixture",
                        "model",
                        serde_json::json!({"state":name}),
                    )),
                })
                .unwrap();
            writer
                .append_auxiliary(&AuxiliaryCall {
                    purpose: "diagnostic".into(),
                    provider: meta.provider.clone(),
                    model: "model".into(),
                    system_bytes: 0,
                    request: Default::default(),
                    elapsed_ms: 1,
                    outcome: AuxiliaryOutcome::Failed {
                        error: "offline".into(),
                    },
                })
                .unwrap();
            expected.push((path, meta));
        }
        drop(store);
        let store = backend();
        assert!(store.reconcile().unwrap().is_empty());
        let all = store.list(&SessionQuery::default()).unwrap();
        assert_eq!(all.sessions.len(), 3);
        let filtered = store
            .list(&SessionQuery {
                project: Some("shared".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(filtered.sessions.len(), 2);
        for (path, meta) in &expected {
            let info = all.sessions.iter().find(|info| &info.path == path).unwrap();
            assert_eq!(info.meta.provider, meta.provider);
            assert_eq!(store.metadata(path).unwrap().meta.provider, meta.provider);
            let (writer, loaded) = store.open_and_load(path).unwrap();
            assert_eq!(loaded.meta.provider, meta.provider);
            assert_eq!(loaded.auxiliary[0].provider, meta.provider);
            assert_eq!(loaded.items[0].opaque().unwrap().provider, "fixture");
            drop(writer);
            assert_eq!(
                filtered.sessions.iter().any(|info| &info.path == path),
                meta.cwd == "shared"
            );
        }
    }
}

#[test]
fn both_backends_reject_bare_provider_headers_without_importing_them() {
    for sqlite in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store: Box<dyn SessionStore> = if sqlite {
            Box::new(LocalStore::new(dir.path()).unwrap())
        } else {
            Box::new(JsonlStore::new(dir.path()).unwrap())
        };
        let path = dir.path().join("sessions/bare.jsonl");
        let bytes = b"{\"format\":\"bruh-session\",\"version\":3,\"meta\":{\"provider\":\"fixture\",\"model\":\"model\",\"cwd\":\"project\"}}\n";
        std::fs::write(&path, bytes).unwrap();
        assert!(store.load(&path).is_err());
        assert!(store.open_and_load(&path).is_err());
        assert_eq!(store.reconcile().unwrap().len(), 1);
        assert!(
            store
                .list(&SessionQuery::default())
                .unwrap()
                .sessions
                .is_empty()
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn both_backends_reject_semantically_corrupt_typed_results() {
    use std::io::Write;
    for sqlite in [false, true] {
        for (kind, output, metadata) in [
            ("json", "{broken", serde_json::json!({})),
            ("raw_text", "x", serde_json::json!({})),
            (
                "raw_text",
                "x",
                serde_json::json!({"read": {
                    "path":"a", "file_bytes":2, "total_lines":1, "start_line":1,
                    "start_byte":0, "end_byte":2, "selected_end_byte":2, "truncated":false
                }}),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store: Box<dyn SessionStore> = if sqlite {
                Box::new(LocalStore::new(dir.path()).unwrap())
            } else {
                Box::new(JsonlStore::new(dir.path()).unwrap())
            };
            let path = dir.path().join("sessions/corrupt.jsonl");
            drop(store.create(&path, &meta("project")).unwrap());
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(
                file,
                "{}",
                serde_json::json!({"kind":"item", "data": {
                    "type":"tool_result", "id":"c", "output":output,
                    "output_kind":kind, "metadata":metadata
                }})
            )
            .unwrap();
            assert!(store.load(&path).is_err(), "{sqlite} {kind}");
            assert!(store.open_and_load(&path).is_err(), "{sqlite} {kind}");
        }
    }
}

/// A script result batched with its report reopens though its value nested
/// as deep as a script may return: the report is bounded before it is
/// journaled, and both readers accept the line.
#[test]
fn a_deep_script_value_batched_with_its_result_reopens() {
    use bruh_core::session::{ExecutionTrace, SessionRecord};
    use bruh_core::tool::{CodeExecution, ToolPresentation};

    for sqlite in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store: Box<dyn SessionStore> = if sqlite {
            Box::new(LocalStore::new(dir.path()).unwrap())
        } else {
            Box::new(JsonlStore::new(dir.path()).unwrap())
        };
        let path = dir.path().join("sessions/deep.jsonl");
        let mut execution: CodeExecution = serde_json::from_value(serde_json::json!({
            "language": "typescript", "source": "", "logs": [], "error": null, "calls": [],
        }))
        .unwrap();
        execution.value = Some(
            serde_json::from_str(&format!("{}0{}", "[".repeat(124), "]".repeat(124))).unwrap(),
        );
        let report = ToolPresentation::CodeExecution(Box::new(execution)).bounded();
        let records = vec![
            SessionRecord::Item(Item::ToolCall {
                id: "deep".into(),
                name: "script".into(),
                args: "{}".into(),
                opaque: None,
            }),
            SessionRecord::Item(Item::ToolResult {
                id: "deep".into(),
                output: "[]".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
                synthetic: None,
                images: Vec::new(),
            }),
            SessionRecord::Execution(ExecutionTrace {
                call_id: "deep".into(),
                calls: Vec::new(),
                omitted: Default::default(),
                presentation: Some(report),
                standalone: Some(false),
            }),
        ];
        let mut writer = store.create(&path, &meta("project")).unwrap();
        writer.append_records(&records[..1]).unwrap();
        // One batch: the result and its report, as the agent commits them.
        writer.append_records(&records[1..]).unwrap();
        writer.sync().unwrap();
        drop(writer);
        let (_, loaded) = store.open_and_load(&path).unwrap();
        assert_eq!(loaded.records, records, "sqlite: {sqlite}");
    }
}

#[test]
fn execution_audit_round_trips_both_backends_without_entering_conversation() {
    use bruh_core::session::{ExecutionTrace, SessionRecord};
    use bruh_core::tool::{CodeExecution, ExecutionCall, ToolPresentation};

    for sqlite in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store: Box<dyn SessionStore> = if sqlite {
            Box::new(LocalStore::new(dir.path()).unwrap())
        } else {
            Box::new(JsonlStore::new(dir.path()).unwrap())
        };
        let path = dir.path().join("sessions/audit.jsonl");
        let outer = Item::ToolCall {
            id: "outer".into(),
            name: "execute".into(),
            args: r#"{"source":"return await tools.read({path: 'private'});"}"#.into(),
            opaque: None,
        };
        let trace = SessionRecord::Execution(ExecutionTrace {
            call_id: "outer".into(),
            calls: vec![ExecutionCall {
                name: "read".into(),
                arguments: r#"{"path":"private"}"#.into(),
                result: "intermediate audit-only value".into(),
                is_error: false,
                computer: Some("devbox".into()),
                elapsed_ms: None,
                images: 0,
            }],
            presentation: Some(ToolPresentation::CodeExecution(Box::new(CodeExecution {
                language: "typescript".into(),
                source: "return await tools.read({path: 'private'});".into(),
                value: Some(serde_json::json!(42)),
                logs: vec!["audit-only log".into()],
                error: None,
                calls: Vec::new(),
                omitted: bruh_core::tool::OmittedCalls {
                    calls: 3,
                    failed: 1,
                },
                files: Vec::new(),
                commits: Vec::new(),
                pushes: Vec::new(),
                tests: Vec::new(),
                // A change with everything set survives the journal whole.
                schedules: vec![bruh_core::tool::ScheduleChange {
                    action: bruh_core::tool::ScheduleAction::Updated,
                    id: "7c1e".into(),
                    name: "Every quarter hour".into(),
                    timing: bruh_core::tool::ScheduleTiming::Cron {
                        cron: "*/15 * * * *".into(),
                        timezone: "Europe/Berlin".into(),
                    },
                    target: bruh_core::tool::ScheduleTarget::Session("s0123456789ab".into()),
                    message: "Check the build.".into(),
                    state: bruh_core::tool::ScheduleState::Active,
                    next_at: Some(1_800_000_000_000),
                    upcoming: vec![1_800_000_900_000, 1_800_001_800_000],
                    changed: vec![
                        bruh_core::tool::ScheduleField::Name,
                        bruh_core::tool::ScheduleField::Timing,
                    ],
                    previous: Some(Box::new(bruh_core::tool::SchedulePrevious {
                        name: "Hourly".into(),
                        timing: bruh_core::tool::ScheduleTiming::At(
                            "2027-01-19T14:30:00+01:00".into(),
                        ),
                        target: bruh_core::tool::ScheduleTarget::New,
                        message: "Old text.".into(),
                    })),
                }],
                schedules_omitted: 2,
                skills: Vec::new(),
                skills_omitted: 0,
            }))),
            omitted: bruh_core::tool::OmittedCalls {
                calls: 3,
                failed: 1,
            },
            // An audit journaled on its own keeps saying so.
            standalone: Some(true),
        });
        let typed = Item::ToolResult {
            id: "outer".into(),
            output: serde_json::json!({"answer": 42}).to_string(),
            output_kind: bruh_core::tool::OutputKind::Json,
            metadata: bruh_core::tool::ResultMetadata {
                computer: Some("devbox".into()),
                ..Default::default()
            },
            elapsed: None,
            is_error: false,
            presentation: None,
            synthetic: None,
            images: Vec::new(),
        };
        let records = vec![
            SessionRecord::Item(outer.clone()),
            trace.clone(),
            SessionRecord::Item(typed.clone()),
        ];
        let mut writer = store.create(&path, &meta("project")).unwrap();
        writer.append_records(&records).unwrap();
        writer.sync().unwrap();
        drop(writer);

        let (mut writer, loaded) = store.open_and_load(&path).unwrap();
        assert_eq!(loaded.records, records);
        assert_eq!(loaded.items, [outer.clone(), typed.clone()]);
        assert!(
            !serde_json::to_string(&loaded.items)
                .unwrap()
                .contains("audit-only")
        );
        assert!(loaded.usage.is_empty());
        assert!(loaded.auxiliary.is_empty());

        writer.append_compaction(&[Item::user("summary")]).unwrap();
        writer.append(&Item::assistant("tail")).unwrap();
        drop(writer);
        let loaded = store.load(&path).unwrap();
        assert_eq!(
            loaded.items,
            [Item::user("summary"), Item::assistant("tail")]
        );
        assert_eq!(loaded.records[0], SessionRecord::Item(outer));
        assert_eq!(loaded.records[1], trace);
        assert_eq!(loaded.records[2], SessionRecord::Item(typed));
        assert!(store.reconcile().unwrap().is_empty());
        assert_eq!(store.load(&path).unwrap().records, loaded.records);
    }
}

#[test]
fn switching_to_jsonl_never_touches_sqlite_names_and_switching_back_reconciles() {
    let dir = tempfile::tempdir().unwrap();
    let sql = LocalStore::new(dir.path()).unwrap();
    let path = dir.path().join("sessions/one.jsonl");
    drop(sql.create(&path, &meta("project")).unwrap());
    let named = sql.rename(&path, 0, Some("persistent name")).unwrap();
    drop(sql);
    let database = std::fs::read(dir.path().join("state.sqlite")).unwrap();
    let plain = JsonlStore::new(dir.path()).unwrap();
    let mut writer = plain.open(&path).unwrap();
    writer.append(&Item::user("without sqlite")).unwrap();
    assert_eq!(plain.metadata(&path).unwrap().name, None);
    assert!(plain.reconcile().unwrap().is_empty());
    assert_eq!(
        plain.list(&SessionQuery::default()).unwrap().sessions.len(),
        1
    );
    assert_eq!(
        std::fs::read(dir.path().join("state.sqlite")).unwrap(),
        database
    );
    assert!(!dir.path().join("state.sqlite-wal").exists());
    drop(writer);
    let sql = LocalStore::new(dir.path()).unwrap();
    sql.reconcile().unwrap();
    let info = sql.metadata(&path).unwrap();
    assert_eq!(info.name, named.name);
    assert_eq!(info.revision, named.revision);
    assert_eq!(
        sql.load(&path).unwrap().items,
        [Item::user("without sqlite")]
    );
}

#[test]
fn both_backends_obey_the_same_journal_lease_and_creation_policy() {
    let dir = tempfile::tempdir().unwrap();
    let jsonl = JsonlStore::new(dir.path()).unwrap();
    let sql = LocalStore::new(dir.path()).unwrap();
    let path = dir.path().join("sessions/one.jsonl");
    let writer = jsonl.create(&path, &meta("project")).unwrap();
    let original = std::fs::read(&path).unwrap();
    assert!(sql.open(&path).is_err());
    assert!(jsonl.open(&path).is_err());
    assert!(sql.create(&path, &meta("other")).is_err());
    assert!(jsonl.create(&path, &meta("other")).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    drop(writer);
    let writer = sql.open(&path).unwrap();
    assert!(jsonl.open(&path).is_err());
    drop(writer);
    assert!(jsonl.open(&path).is_ok());
}

#[test]
fn header_scan_keysets_match_sqlite_for_ties_filters_and_external_paths() {
    let dir = tempfile::tempdir().unwrap();
    let jsonl = JsonlStore::new(dir.path()).unwrap();
    for i in 0..107 {
        let path = dir.path().join(format!("sessions/{i:03}.jsonl"));
        drop(
            jsonl
                .create(&path, &meta(if i % 2 == 0 { "a" } else { "b" }))
                .unwrap(),
        );
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(100))
            .unwrap();
    }
    // Component-wise Path ordering differs from bytewise SQL ordering here.
    for suffix in ["prefix/one.jsonl", "prefix-two.jsonl"] {
        let path = dir.path().join(suffix);
        drop(jsonl.create(&path, &meta("a")).unwrap());
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(100))
            .unwrap();
    }
    let sql = LocalStore::new(dir.path()).unwrap();
    sql.reconcile().unwrap();
    for suffix in ["prefix/one.jsonl", "prefix-two.jsonl"] {
        drop(sql.open(&dir.path().join(suffix)).unwrap());
    }
    for project in [None, Some("a".to_owned()), Some("none".to_owned())] {
        let mut query = SessionQuery {
            project,
            limit: 13,
            ..Default::default()
        };
        let mut count = 0;
        loop {
            let page = jsonl.list(&query).unwrap();
            let indexed = sql.list(&query).unwrap();
            assert_eq!(
                page.sessions.iter().map(|s| &s.path).collect::<Vec<_>>(),
                indexed.sessions.iter().map(|s| &s.path).collect::<Vec<_>>()
            );
            assert!(page.sessions.len() <= query.limit);
            count += page.sessions.len();
            if page.next.is_none() {
                assert!(indexed.next.is_none());
                break;
            }
            query.after = page.next;
        }
        assert_eq!(
            count,
            match query.project.as_deref() {
                None => 109,
                Some("a") => 56,
                _ => 0,
            }
        );
    }
    for limit in [0, 201] {
        assert!(
            jsonl
                .list(&SessionQuery {
                    limit,
                    ..Default::default()
                })
                .is_err()
        );
    }
    let cursor = jsonl.list(&SessionQuery::default()).unwrap().next.unwrap();
    assert!(
        jsonl
            .list(&SessionQuery {
                project: Some("a".into()),
                after: Some(cursor),
                ..Default::default()
            })
            .is_err()
    );
}

#[test]
fn scans_discover_external_changes_and_never_import_historical_or_malformed_headers() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(dir.path()).unwrap();
    let path = dir.path().join("sessions/good.jsonl");
    drop(store.create(&path, &meta("project")).unwrap());
    std::fs::write(dir.path().join("sessions/old.jsonl"), b"{\"kind\":\"meta\",\"version\":1,\"provider\":{\"type\":\"fixture\",\"name\":\"default\"},\"model\":\"model\",\"cwd\":\"project\"}\n").unwrap();
    std::fs::write(dir.path().join("sessions/bad.jsonl"), b"bad\n").unwrap();
    assert_eq!(store.reconcile().unwrap().len(), 2);
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        1
    );
    std::fs::remove_file(path).unwrap();
    assert!(
        store
            .list(&SessionQuery::default())
            .unwrap()
            .sessions
            .is_empty()
    );
    assert!(!dir.path().join("state.sqlite").exists());
}

#[test]
fn jsonl_migration_is_database_free_rerunnable_and_preserves_backups() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(dir.path()).unwrap();
    let path = dir.path().join("sessions/old.jsonl");
    let original = b"{\"kind\":\"meta\",\"version\":1,\"provider\":{\"type\":\"fixture\",\"name\":\"default\"},\"model\":\"model\",\"cwd\":\"project\"}\n{\"kind\":\"item\",\"type\":\"message\",\"role\":\"user\",\"text\":\"history\"}\n";
    std::fs::write(&path, original).unwrap();
    let report = migration::migrate_jsonl(&store, &[]).unwrap();
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(store.load(&path).unwrap().items, [Item::user("history")]);
    assert_eq!(
        std::fs::read(path.with_file_name("old.jsonl.v1.bak")).unwrap(),
        original
    );
    assert!(!dir.path().join("state.sqlite").exists());
    let current = std::fs::read(&path).unwrap();
    let report = migration::migrate_jsonl(&store, &[]).unwrap();
    assert!(matches!(report.completed[0].1, migration::Outcome::Current));
    assert_eq!(std::fs::read(&path).unwrap(), current);
    assert!(!dir.path().join("state.sqlite").exists());
}

#[test]
fn opening_and_loading_together_registers_external_journals_in_both_backends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("elsewhere/external.jsonl");
    {
        let other = JsonlStore::new(&dir.path().join("other")).unwrap();
        let mut writer = other.create(&path, &meta("p")).unwrap();
        writer.append(&Item::user("kept")).unwrap();
    }
    let jsonl = JsonlStore::new(dir.path()).unwrap();
    let (writer, loaded) = jsonl.open_and_load(&path).unwrap();
    assert_eq!(loaded.items, [Item::user("kept")]);
    let listed = jsonl.list(&SessionQuery::default()).unwrap().sessions;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path, writer.path());
    drop(writer);

    let sql = LocalStore::new(dir.path()).unwrap();
    assert!(sql.metadata(&path).is_err());
    let (writer, loaded) = sql.open_and_load(&path).unwrap();
    assert_eq!(loaded.items, [Item::user("kept")]);
    assert_eq!(sql.metadata(&path).unwrap().path, writer.path());
}
