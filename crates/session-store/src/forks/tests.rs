use super::*;
use crate::{JsonlStore, LocalStore};
use bruh_core::item::Image;
use bruh_core::session::{AuxiliaryCall, AuxiliaryOutcome, ExecutionTrace, InUse, PostCommitError};
use bruh_core::session_store::{SessionInfo, SessionPage, SessionQuery};
use bruh_core::tool::{CodeExecution, ExecutionCall, OutputKind, ToolPresentation};
use bruh_core::{Item, Opaque, PluginRecord, Usage};

fn meta() -> Meta {
    Meta {
        provider: bruh_core::provider::ProviderId::new("fixture", "default"),
        model: "effective-model".into(),
        cwd: "/effective/project".into(),
    }
}

fn provenance(count: usize) -> ForkProvenance {
    ForkProvenance {
        source_id: "unsaved-source".into(),
        source_agent: Some("root".into()),
        source_incarnation: "source-incarnation".into(),
        source_generation: 7,
        source_publication: 11,
        record_count: count,
        request_id: Some("human-fork-request".into()),
        effort: Some("high".into()),
    }
}

fn each_backend(test: impl Fn(&dyn SessionStore, &Path)) {
    for sqlite in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store: Box<dyn SessionStore> = if sqlite {
            Box::new(LocalStore::new(dir.path()).unwrap())
        } else {
            Box::new(JsonlStore::new(dir.path()).unwrap())
        };
        test(store.as_ref(), dir.path());
        if !sqlite {
            assert!(!dir.path().join("state.sqlite").exists());
        }
    }
}

fn presentation() -> ToolPresentation {
    ToolPresentation::CodeExecution(Box::new(CodeExecution {
        language: "typescript".into(),
        source: "export default 1".into(),
        value: Some(serde_json::json!(1)),
        logs: vec!["retained log".into()],
        error: None,
        calls: vec![ExecutionCall {
            name: "read".into(),
            arguments: "{\"path\":\"attachment.png\"}".into(),
            result: "read completed".into(),
            is_error: false,
            computer: Some("workstation".into()),
            elapsed_ms: None,
            images: 0,
        }],
        omitted: Default::default(),
        files: Vec::new(),
        commits: Vec::new(),
        pushes: Vec::new(),
        tests: Vec::new(),
        schedules: Vec::new(),
        schedules_omitted: 0,
        skills: Vec::new(),
        skills_omitted: 0,
        messages: Vec::new(),
        messages_omitted: 0,
        activity: None,
    }))
}

fn records() -> Vec<SessionRecord> {
    let usage = Usage {
        input: 19,
        output: 3,
        ..Default::default()
    };
    vec![
        SessionRecord::Item(Item::user("superseded user message")),
        SessionRecord::Plugin(PluginRecord::new(
            "goal",
            1,
            serde_json::json!({"active":true}),
        )),
        SessionRecord::Usage(usage.into()),
        SessionRecord::AuxiliaryUsage(usage.into()),
        SessionRecord::Auxiliary(AuxiliaryCall {
            purpose: "compaction".into(),
            provider: bruh_core::provider::ProviderId::new("fixture", "default"),
            model: "fixture-model".into(),
            system_bytes: 32,
            request: Default::default(),
            elapsed_ms: 7,
            outcome: AuxiliaryOutcome::Completed {
                response: Default::default(),
                usage,
            },
        }),
        SessionRecord::Compacted(vec![Item::user("first compaction")]),
        SessionRecord::Item(Item::assistant("superseded assistant message")),
        SessionRecord::Compacted(vec![Item::user("latest compaction")]),
        SessionRecord::Item(Item::Reasoning {
            text: "reasoning summary".into(),
            opaque: Some(Opaque::new(
                "fixture",
                "effective-model",
                serde_json::json!({"signature":"retained"}),
            )),
        }),
        SessionRecord::Item(Item::ToolCall {
            id: "completed".into(),
            name: "script".into(),
            args: "{\"source\":\"export default 1\"}".into(),
            opaque: Some(Opaque::new(
                "fixture",
                "effective-model",
                serde_json::json!({"call_signature":"retained"}),
            )),
        }),
        SessionRecord::Item(Item::ToolResult {
            id: "completed".into(),
            output: "{\"attachment\":\"immutable-upload.png\"}".into(),
            output_kind: OutputKind::Json,
            metadata: Default::default(),
            elapsed: Some(std::time::Duration::from_millis(123)),
            is_error: false,
            presentation: Some(presentation()),
            synthetic: None,
            images: vec![Image {
                media_type: "image/png".into(),
                data: "live-only-base64".into(),
            }],
        }),
        SessionRecord::Execution(ExecutionTrace {
            call_id: "completed".into(),
            calls: vec![],
            presentation: Some(presentation()),
            omitted: Default::default(),
        }),
        SessionRecord::Item(Item::ToolCall {
            id: "unanswered".into(),
            name: "bash".into(),
            args: "{\"command\":\"might-have-started\"}".into(),
            opaque: None,
        }),
    ]
}

#[test]
fn a_fork_preserves_request_history_without_inheriting_its_owed_reply() {
    use bruh_core::durable::{Durable, Fact};
    each_backend(|store, home| {
        let destination = home.join("sessions/fork.jsonl");
        let prefix = vec![
            SessionRecord::Item(Item::user("request")),
            SessionRecord::Durable(Fact::RequestAccepted {
                from: "root".into(),
                id: "7".into(),
            }),
            SessionRecord::Durable(Fact::RequestHeld {
                id: "7".into(),
                task: "task-1".into(),
            }),
        ];
        assert!(Durable::fold(&prefix).needs_work());
        let lineage = provenance(prefix.len());
        let created = fork(store, &destination, &meta(), &prefix, &lineage).unwrap();
        assert_eq!(&created.loaded.records[..prefix.len()], prefix.as_slice());
        assert_eq!(created.metadata.provenance, lineage);
        let replayed = Durable::fold(&store.load(&destination).unwrap().records);
        assert!(replayed.owed.is_empty() && replayed.held.is_empty());

        // The last physical record still uses the old tagged vocabulary.
        #[derive(serde::Deserialize)]
        #[serde(tag = "fact", rename_all = "snake_case")]
        enum OlderFact {
            InputAccepted { ids: Vec<String> },
        }
        let text = std::fs::read_to_string(&destination).unwrap();
        let line: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(line["kind"], "durable");
        let OlderFact::InputAccepted { ids } =
            serde_json::from_value(line["data"].clone()).unwrap();
        assert!(ids.is_empty());
    });
}

#[test]
fn published_prefix_is_complete_normalized_independent_and_durable_on_both_backends() {
    each_backend(|store, home| {
        let source = home.join("sessions/source.jsonl");
        let mut source_writer = store.create(&source, &meta()).unwrap();
        source_writer
            .append(&Item::user("source journal stays leased"))
            .unwrap();
        let before = std::fs::read(&source).unwrap();
        let source_fp = fingerprint(&source).unwrap();
        let destination = home.join("sessions/fork.jsonl");
        let prefix = records();
        let lineage = provenance(prefix.len());
        let created = fork(store, &destination, &meta(), &prefix, &lineage).unwrap();

        assert_eq!(std::fs::read(&source).unwrap(), before);
        assert!(fingerprint(&source).unwrap() == source_fp);
        let mut normalized = prefix.clone();
        for record in &mut normalized {
            if let SessionRecord::Item(Item::ToolResult {
                images,
                presentation,
                ..
            }) = record
            {
                images.clear();
                *presentation = None;
            }
        }
        assert_eq!(created.loaded.records, normalized);
        assert_ne!(
            created.loaded.records, prefix,
            "live-only image/presentation must not survive first replay"
        );
        assert_eq!(created.loaded.items[0], Item::user("latest compaction"));
        assert_eq!(created.loaded.usage.len(), 2);
        assert_eq!(created.loaded.auxiliary.len(), 1);
        assert_eq!(created.metadata.provenance, lineage);
        assert_eq!(
            created.metadata.destination,
            destination.canonicalize().unwrap()
        );
        assert_eq!(created.metadata.meta.model, "effective-model");
        assert!(created.metadata.created_at_ms > 0);
        assert_eq!(
            fork_metadata(&destination).unwrap().unwrap().provenance,
            lineage
        );
        assert_eq!(
            store.metadata(&destination).unwrap().meta.model,
            "effective-model"
        );
        assert_eq!(store.load(&destination).unwrap().records, normalized);
        // A line for every record, after the header, rather than one batch
        // line that only a single thread could decode.
        assert_eq!(
            std::fs::read(&destination)
                .unwrap()
                .iter()
                .filter(|byte| **byte == b'\n')
                .count(),
            prefix.len() + 1
        );
        assert_eq!(
            store.saved_effort(&destination).unwrap().as_deref(),
            Some("high")
        );
        assert_eq!(store.saved_effort(&source).unwrap(), None);
        assert_eq!(
            store.context_measurement_start(&destination).unwrap(),
            prefix.len()
        );
        assert_eq!(store.context_measurement_start(&source).unwrap(), 0);
        assert!(
            store
                .open(&destination)
                .err()
                .unwrap()
                .downcast_ref::<InUse>()
                .is_some()
        );
        assert_eq!(
            std::fs::read_dir(home.join("sessions")).unwrap().count(),
            3,
            "staging artifacts leaked"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [&destination, &metadata_path(&destination)] {
                assert_eq!(
                    std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
        // The source can continue with its original lease while the fork is open.
        source_writer
            .append(&Item::assistant("later source output"))
            .unwrap();
        assert_eq!(store.load(&destination).unwrap().records, normalized);
        drop(created);
        let (mut writer, reloaded) = store.open_and_load(&destination).unwrap();
        assert_eq!(reloaded.records, normalized);
        writer.append(&Item::user("fork-local input")).unwrap();
        assert_eq!(
            store.context_measurement_start(&destination).unwrap(),
            prefix.len()
        );
        assert_eq!(store.load(&source).unwrap().records.len(), 2);
        assert_eq!(
            store.load(&destination).unwrap().records.len(),
            normalized.len() + 1
        );
    });
}

#[test]
fn inactive_saved_replay_is_read_only_and_rejects_live_writers() {
    use std::io::Write;

    each_backend(|store, home| {
        let source = home.join("sessions/saved.jsonl");
        let mut writer = store.create(&source, &meta()).unwrap();
        writer.append(&Item::user("saved source")).unwrap();
        assert!(
            crate::load_inactive(&source)
                .err()
                .unwrap()
                .downcast_ref::<InUse>()
                .is_some()
        );
        drop(writer);
        // Saved replay deliberately tolerates but never repairs a torn tail.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&source)
            .unwrap()
            .write_all(b"{\"kind\":\"item\",\"data\":")
            .unwrap();
        let bytes = std::fs::read(&source).unwrap();
        let before = fingerprint(&source).unwrap();
        let concurrent_reader = std::fs::File::open(&source).unwrap();
        concurrent_reader.try_lock_shared().unwrap();
        let loaded = crate::load_inactive(&source).unwrap();
        assert_eq!(loaded.items, [Item::user("saved source")]);
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
        assert!(fingerprint(&source).unwrap() == before);
    });
}

#[test]
fn staging_is_not_discoverable_and_registration_sees_a_complete_prefix() {
    each_backend(|store, home| {
        let destination = home.join("sessions/fork.jsonl");
        let prefix = records();
        let created = fork_with_prepublication(
            store,
            &destination,
            &meta(),
            &prefix,
            &provenance(prefix.len()),
            || {
                assert!(!destination.exists());
                assert!(!metadata_path(&destination).exists());
                assert!(store.list(&SessionQuery::default())?.sessions.is_empty());
                assert!(store.reconcile()?.is_empty());
                let staged: Vec<_> =
                    std::fs::read_dir(home.join("sessions"))?.collect::<std::io::Result<_>>()?;
                assert_eq!(staged.len(), 1);
                assert!(staged[0].file_type()?.is_dir());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(staged[0].metadata()?.permissions().mode() & 0o777, 0o700);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(created.loaded.records.len(), prefix.len());
        assert_eq!(
            store.list(&SessionQuery::default()).unwrap().sessions.len(),
            1
        );
    });
}

#[test]
fn an_empty_unsaved_or_persistence_free_source_gets_an_eager_resumable_destination() {
    each_backend(|store, home| {
        let destination = home.join("sessions/empty.jsonl");
        assert!(fork_metadata(&destination).unwrap().is_none());
        let mut lineage = provenance(0);
        lineage.effort = None;
        let created = fork(store, &destination, &meta(), &[], &lineage).unwrap();
        assert_eq!(store.saved_effort(&destination).unwrap(), None);
        assert_eq!(store.context_measurement_start(&destination).unwrap(), 0);
        assert!(created.loaded.records.is_empty());
        assert_eq!(
            store.list(&SessionQuery::default()).unwrap().sessions.len(),
            1
        );
        drop(created);
        assert!(
            store
                .open_and_load(&destination)
                .unwrap()
                .1
                .records
                .is_empty()
        );
    });
}

#[test]
fn failures_before_publication_leave_no_discoverable_journal_or_staging_artifacts() {
    each_backend(|store, home| {
        let destination = home.join("sessions/fail.jsonl");
        let valid = vec![SessionRecord::Item(Item::user("captured"))];
        let error =
            fork_with_prepublication(store, &destination, &meta(), &valid, &provenance(1), || {
                anyhow::bail!("injected settings/setup failure")
            })
            .err()
            .unwrap();
        assert!(error.downcast_ref::<ForkPublished>().is_none());
        assert!(!destination.exists());
        assert!(!metadata_path(&destination).exists());
        assert_eq!(std::fs::read_dir(home.join("sessions")).unwrap().count(), 0);

        let invalid = vec![SessionRecord::Item(Item::ToolResult {
            id: "malformed".into(),
            output: "{broken".into(),
            output_kind: OutputKind::Json,
            metadata: Default::default(),
            elapsed: None,
            is_error: false,
            presentation: None,
            synthetic: None,
            images: vec![],
        })];
        assert!(fork(store, &destination, &meta(), &invalid, &provenance(1)).is_err());
        assert!(fork(store, &destination, &meta(), &valid, &provenance(2)).is_err());
        let invalid = vec![SessionRecord::Plugin(PluginRecord::new(
            "bad/name",
            1,
            serde_json::Value::Null,
        ))];
        assert!(fork(store, &destination, &meta(), &invalid, &provenance(1)).is_err());
        assert!(
            store
                .list(&SessionQuery::default())
                .unwrap()
                .sessions
                .is_empty()
        );
        assert_eq!(std::fs::read_dir(home.join("sessions")).unwrap().count(), 0);
    });
}

#[test]
fn cancellation_winning_the_prepublication_gate_removes_only_private_staging() {
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::mpsc;

    const PENDING: u8 = 0;
    const PUBLISHING: u8 = 1;
    const CANCELLED: u8 = 2;
    each_backend(|store, home| {
        let source = home.join("sessions/source.jsonl");
        let mut source_writer = store.create(&source, &meta()).unwrap();
        source_writer
            .append(&Item::user("source remains open"))
            .unwrap();
        let source_bytes = std::fs::read(&source).unwrap();
        let source_fp = fingerprint(&source).unwrap();
        let destination = home.join("sessions/cancelled.jsonl");
        let state = AtomicU8::new(PENDING);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (cancel_tx, cancel_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let state = &state;
            let destination = &destination;
            let worker = scope.spawn(move || {
                let prefix = vec![SessionRecord::Item(Item::user("captured prefix"))];
                fork_with_prepublication(
                    store,
                    destination,
                    &meta(),
                    &prefix,
                    &provenance(1),
                    || {
                        assert!(!destination.exists());
                        assert!(!metadata_path(destination).exists());
                        ready_tx.send(())?;
                        cancel_rx.recv()?;
                        ensure!(
                            state
                                .compare_exchange(
                                    PENDING,
                                    PUBLISHING,
                                    Ordering::AcqRel,
                                    Ordering::Acquire
                                )
                                .is_ok(),
                            "fork setup was cancelled before publication"
                        );
                        Ok(())
                    },
                )
            });
            ready_rx.recv().unwrap();
            state
                .compare_exchange(PENDING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
                .unwrap();
            cancel_tx.send(()).unwrap();
            let error = worker.join().unwrap().err().unwrap();
            assert!(error.to_string().contains("cancelled before publication"));
            assert!(error.downcast_ref::<ForkPublished>().is_none());
        });
        assert_eq!(state.load(Ordering::Acquire), CANCELLED);
        assert!(!destination.exists());
        assert!(!metadata_path(&destination).exists());
        assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
        assert!(fingerprint(&source).unwrap() == source_fp);
        assert_eq!(std::fs::read_dir(home.join("sessions")).unwrap().count(), 1);
        assert_eq!(
            store.list(&SessionQuery::default()).unwrap().sessions.len(),
            1
        );
        source_writer
            .append(&Item::assistant("source still owns its writer"))
            .unwrap();
    });
}

#[test]
fn existing_journals_and_abandoned_sidecar_reservations_are_never_overwritten() {
    each_backend(|store, home| {
        let destination = home.join("sessions/existing.jsonl");
        let mut original = store.create(&destination, &meta()).unwrap();
        original.append(&Item::user("original")).unwrap();
        let bytes = std::fs::read(&destination).unwrap();
        assert!(fork(store, &destination, &meta(), &[], &provenance(0)).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), bytes);
        assert!(!metadata_path(&destination).exists());

        let destination = home.join("sessions/orphan.jsonl");
        let sidecar = metadata_path(&destination);
        std::fs::write(&sidecar, "do not overwrite abandoned reservation").unwrap();
        assert!(fork(store, &destination, &meta(), &[], &provenance(0)).is_err());
        assert!(!destination.exists());
        assert_eq!(
            std::fs::read_to_string(sidecar).unwrap(),
            "do not overwrite abandoned reservation"
        );
    });
}

#[test]
fn journal_collision_after_preparation_does_not_clobber_or_leak_our_metadata() {
    each_backend(|store, home| {
        let destination = home.join("sessions/collision.jsonl");
        let error =
            fork_with_prepublication(store, &destination, &meta(), &[], &provenance(0), || {
                std::fs::write(&destination, "other creator")?;
                Ok(())
            })
            .err()
            .unwrap();
        assert!(error.downcast_ref::<ForkPublished>().is_none());
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "other creator"
        );
        assert!(!metadata_path(&destination).exists());
        assert_eq!(std::fs::read_dir(home.join("sessions")).unwrap().count(), 1);
    });
}

#[test]
fn concurrent_creators_publish_exactly_one_complete_fork() {
    each_backend(|store, home| {
        let destination = home.join("sessions/race.jsonl");
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|index| {
                    let destination = &destination;
                    let ready = &ready;
                    scope.spawn(move || {
                        let prefix =
                            vec![SessionRecord::Item(Item::user(format!("creator {index}")))];
                        let mut lineage = provenance(1);
                        lineage.source_id = format!("creator {index}");
                        fork_with_prepublication(
                            store,
                            destination,
                            &meta(),
                            &prefix,
                            &lineage,
                            || {
                                ready.wait();
                                Ok(())
                            },
                        )
                    })
                })
                .collect();
            let results: Vec<_> = handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect();
            assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
            let created = results.into_iter().find_map(Result::ok).unwrap();
            assert_eq!(
                created.loaded.items,
                [Item::user(&created.metadata.provenance.source_id)]
            );
        });
        assert_eq!(store.load(&destination).unwrap().records.len(), 1);
        assert_eq!(std::fs::read_dir(home.join("sessions")).unwrap().count(), 2);
    });
}

struct FailingCatalog<'a>(&'a dyn SessionStore);

impl SessionStore for FailingCatalog<'_> {
    fn create(&self, _: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
        panic!("fork must not create a public header-only journal")
    }
    fn open(&self, _: &Path) -> Result<Box<dyn SessionWriter>> {
        panic!("use combined destination adoption")
    }
    fn load(&self, _: &Path) -> Result<Loaded> {
        panic!("fork must not load a source journal")
    }
    fn open_and_load(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Loaded)> {
        assert!(
            fork_metadata(path)?.is_some(),
            "settings must precede discovery"
        );
        assert_eq!(
            load(path)?.records.len(),
            1,
            "registration must see a complete prefix"
        );
        Err(PostCommitError("injected catalog registration failure".into()).into())
    }
    fn list(&self, query: &SessionQuery) -> Result<SessionPage> {
        self.0.list(query)
    }
    fn metadata(&self, path: &Path) -> Result<SessionInfo> {
        self.0.metadata(path)
    }
    fn rename(&self, path: &Path, revision: u64, name: Option<&str>) -> Result<SessionInfo> {
        self.0.rename(path, revision, name)
    }
    fn reconcile(&self) -> Result<Vec<String>> {
        self.0.reconcile()
    }
}

#[test]
fn postpublication_failure_returns_explicit_recoverable_identity_and_never_rolls_back() {
    each_backend(|store, home| {
        let destination = home.join("sessions/recoverable.jsonl");
        let prefix = vec![SessionRecord::Item(Item::user("complete captured prefix"))];
        let error = fork(
            &FailingCatalog(store),
            &destination,
            &meta(),
            &prefix,
            &provenance(1),
        )
        .err()
        .unwrap();
        let published = error.downcast_ref::<ForkPublished>().unwrap();
        assert_eq!(published.destination, destination.canonicalize().unwrap());
        assert!(published.cause.downcast_ref::<PostCommitError>().is_some());
        assert_eq!(load(&destination).unwrap().records, prefix);
        assert!(fork_metadata(&destination).unwrap().is_some());
        assert_eq!(std::fs::read_dir(home.join("sessions")).unwrap().count(), 2);
        assert!(store.reconcile().unwrap().is_empty());
        let (writer, loaded) = store.open_and_load(&destination).unwrap();
        assert_eq!(loaded.records, prefix);
        assert_eq!(
            store.metadata(writer.path()).unwrap().meta.model,
            "effective-model"
        );
        assert!(fork(store, &destination, &meta(), &prefix, &provenance(1)).is_err());
    });
}

#[test]
fn metadata_survives_backend_reopening_and_rejects_invalid_identity_or_lineage() {
    let home = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(home.path()).unwrap();
    let destination = home.path().join("sessions/fork.jsonl");
    let mut effective = meta();
    effective.provider = bruh_core::provider::ProviderId::new("fixture", "secondary");
    drop(fork(&store, &destination, &effective, &[], &provenance(0)).unwrap());
    drop(store);
    let sql = LocalStore::new(home.path()).unwrap();
    sql.reconcile().unwrap();
    assert_eq!(
        fork_metadata(&destination).unwrap().unwrap().provenance,
        provenance(0)
    );
    let sidecar = metadata_path(&destination);
    let mut metadata = fork_metadata(&destination).unwrap().unwrap();
    assert_eq!(metadata.meta.provider, effective.provider);
    assert_eq!(
        sql.metadata(&destination).unwrap().meta.provider,
        effective.provider
    );
    assert_eq!(
        sql.load(&destination).unwrap().meta.provider,
        effective.provider
    );
    let mut invalid = serde_json::to_value(&metadata).unwrap();
    assert_eq!(
        invalid["meta"]["provider"],
        serde_json::json!({"type":"fixture","name":"secondary"})
    );
    invalid["meta"]["provider"] = serde_json::json!("fixture");
    std::fs::write(&sidecar, serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert!(fork_metadata(&destination).is_err());
    metadata.destination = home.path().join("sessions/different.jsonl");
    std::fs::write(&sidecar, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert!(fork_metadata(&destination).is_err());
    assert!(sql.saved_effort(&destination).is_err());
    assert!(sql.context_measurement_start(&destination).is_err());
}

#[cfg(unix)]
#[test]
fn existing_symlinks_are_never_followed_or_overwritten() {
    each_backend(|store, home| {
        let untouched = home.join("untouched");
        std::fs::write(&untouched, "untouched").unwrap();
        let destination = home.join("sessions/link.jsonl");
        std::os::unix::fs::symlink(&untouched, &destination).unwrap();
        assert!(fork(store, &destination, &meta(), &[], &provenance(0)).is_err());
        assert_eq!(std::fs::read_to_string(&untouched).unwrap(), "untouched");
        assert!(
            std::fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let destination = home.join("sessions/meta-link.jsonl");
        std::os::unix::fs::symlink(&untouched, metadata_path(&destination)).unwrap();
        assert!(fork(store, &destination, &meta(), &[], &provenance(0)).is_err());
        assert!(fork_metadata(&destination).is_err());
        assert!(!destination.exists());
        assert_eq!(std::fs::read_to_string(untouched).unwrap(), "untouched");
    });
}
