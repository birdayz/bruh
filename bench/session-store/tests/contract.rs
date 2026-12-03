use std::io::Write;

use anyhow::Result;
use bruh_core::Item;
use bruh_session_store_prototype::{
    Info, Jsonl, Mode, Query, Record, SessionStore, Sqlite, Usage, assert_loaded_equal, fixture,
};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    files: Jsonl,
    sqlite: Sqlite,
    indexed: Sqlite,
}

impl Fixture {
    fn new(n: i64) -> Result<Self> {
        let dir = TempDir::new()?;
        let files = Jsonl::new(dir.path())?;
        for id in 1..=n {
            files.create(
                &fixture::info(id),
                &fixture::records(id, 3, 100, true, if id == 1 { 128 } else { 0 }),
            )?;
        }
        let sqlite = Sqlite::open(&dir.path().join("sql.db"), files.clone(), Mode::Payloads)?;
        let indexed = Sqlite::open(&dir.path().join("index.db"), files.clone(), Mode::Offsets)?;
        let mut this = Self {
            _dir: dir,
            files,
            sqlite,
            indexed,
        };
        for id in this.files.ids()? {
            this.import(id)?;
        }
        Ok(this)
    }
    fn import(&mut self, id: i64) -> Result<()> {
        let info = self.files.info(id)?;
        let positions = self.files.scan(id)?;
        let len = std::fs::metadata(self.files.path(id))?.len();
        self.sqlite.import(&info, &positions, len)?;
        self.indexed.import(&info, &positions, len)?;
        Ok(())
    }
    fn stores(&self) -> [&dyn SessionStore; 3] {
        [&self.files, &self.sqlite, &self.indexed]
    }
    fn store_mut(&mut self, n: usize) -> &mut dyn SessionStore {
        match n {
            0 => &mut self.files,
            1 => &mut self.sqlite,
            _ => &mut self.indexed,
        }
    }
}

fn all() -> Query<'static> {
    Query {
        limit: 100_000,
        ..Default::default()
    }
}

#[test]
fn all_adapters_replay_core_items_usage_and_diagnostics_exactly() -> Result<()> {
    let f = Fixture::new(4)?;
    for id in 1..=4 {
        let loaded = f.files.load(id)?;
        let replay = serde_json::to_value(f.files.replay(id)?)?;
        for store in f.stores() {
            assert_loaded_equal(&loaded, &store.load(id)?);
            assert_eq!(serde_json::to_value(store.replay(id)?)?, replay);
        }
    }
    Ok(())
}

#[test]
fn opaque_state_survives_and_ephemeral_images_follow_current_jsonl_policy() -> Result<()> {
    let mut f = Fixture::new(1)?;
    let records = fixture::records(2, 2, 100, false, 4096);
    f.files.create(&fixture::info(2), &records)?;
    f.import(2)?;
    for store in f.stores() {
        assert_loaded_equal(&f.files.load(2)?, &store.load(2)?);
        assert!(
            store
                .replay(2)?
                .items
                .iter()
                .all(|i| !matches!(i,Item::ToolResult { images, .. } if !images.is_empty()))
        );
    }
    Ok(())
}

#[test]
fn keysets_cover_tied_timestamps_without_skips_or_duplicates() -> Result<()> {
    let f = Fixture::new(85)?;
    for project in [None, Some("/projects/project-01")] {
        let expected = f.files.list(&Query { project, ..all() })?;
        for store in f.stores() {
            let mut got = Vec::new();
            let mut after = None;
            loop {
                let rows = store.list(&Query {
                    project,
                    after,
                    limit: 7,
                })?;
                if rows.is_empty() {
                    break;
                }
                after = rows.last().map(Info::key);
                got.extend(rows);
                assert!(got.len() <= expected.len());
            }
            assert_eq!(got, expected, "{}", store.label());
            assert!(
                store
                    .list(&Query {
                        limit: 0,
                        ..Default::default()
                    })?
                    .is_empty()
            );
        }
    }
    Ok(())
}

#[test]
fn word_search_deduplicates_before_filtering_and_keyset_pagination() -> Result<()> {
    let mut f = Fixture::new(45)?;
    f.files
        .create(&fixture::info(997), &fixture::records(997, 4, 100, true, 0))?;
    f.import(997)?;
    for word in [
        "sessionword",
        "SESSIONWORD",
        "rareterm",
        "absenttokenqz",
        "Topic",
    ] {
        for project in [None, Some("/projects/project-01")] {
            let query = Query { project, ..all() };
            let expected = f.files.search(word, &query)?;
            for store in f.stores() {
                let mut got = Vec::new();
                let mut after = None;
                loop {
                    let rows = store.search(
                        word,
                        &Query {
                            project,
                            after,
                            limit: 3,
                        },
                    )?;
                    if rows.is_empty() {
                        break;
                    }
                    after = rows.last().map(Info::key);
                    got.extend(rows);
                    assert!(got.len() <= expected.len());
                }
                assert_eq!(got, expected, "{}: {word}", store.label());
                assert!(store.search("x OR y", &query).is_err());
                assert!(store.search("日本語", &query).is_err());
            }
        }
    }
    Ok(())
}

#[test]
fn rename_is_revisioned_searchable_and_does_not_rewrite_activity_or_items() -> Result<()> {
    for adapter in 0..3 {
        let mut f = Fixture::new(1)?;
        let store = f.store_mut(adapter);
        let before = store.list(&all())?[0].clone();
        let loaded = store.load(1)?;
        store.rename(1, 0, Some("renamedneedle 日本語"))?;
        let after = store.list(&all())?[0].clone();
        assert_eq!(after.activity, before.activity);
        assert_eq!(after.created, before.created);
        assert_eq!(after.revision, 1);
        assert_eq!(store.search("renamedneedle", &all())?.len(), 1);
        assert!(store.search("Topic", &all())?.is_empty());
        assert!(store.rename(1, 0, Some("stale update")).is_err());
        assert_loaded_equal(&loaded, &store.load(1)?);
        store.rename(1, 1, None)?;
        assert!(store.list(&all())?[0].name.is_none());
        assert!(store.search("renamedneedle", &all())?.is_empty());
    }
    Ok(())
}

#[test]
fn appends_preserve_projection_and_cost_and_reject_stale_heads() -> Result<()> {
    for adapter in 0..3 {
        let mut f = Fixture::new(1)?;
        let before = f.files.scan(1)?.len() as i64;
        let extra = [
            Record::Compacted {
                items: vec![Item::user("new checkpoint")],
            },
            Record::Item(Item::assistant("appendneedle")),
            Record::Usage(Usage {
                input: 1234,
                output: 50,
                ..Default::default()
            }),
        ];
        let mut expected = Jsonl::new(&f._dir.path().join("expected"))?;
        expected.create(&fixture::info(1), &fixture::records(1, 3, 100, true, 128))?;
        expected.append(1, before, &extra, 1_800_000_000)?;
        let store = f.store_mut(adapter);
        assert_eq!(store.append(1, before, &extra, 1_800_000_000)?, before + 3);
        assert!(store.append(1, before, &extra, 1_800_000_000).is_err());
        assert_loaded_equal(&expected.load(1)?, &store.load(1)?);
        assert_eq!(
            serde_json::to_value(store.replay(1)?)?,
            serde_json::to_value(expected.replay(1)?)?
        );
        assert_eq!(store.search("appendneedle", &all())?.len(), 1);
    }
    Ok(())
}

#[test]
fn sql_batch_failure_rolls_back_items_fts_cost_and_head_together() -> Result<()> {
    let mut f = Fixture::new(1)?;
    let before = f.sqlite.replay(1)?;
    let head = f.sqlite.head(1)?;
    f.sqlite.connection.execute_batch("CREATE TRIGGER reject_usage BEFORE INSERT ON records WHEN NEW.kind='usage' BEGIN SELECT RAISE(ABORT,'injected failure'); END;")?;
    assert!(
        f.sqlite
            .append(
                1,
                head,
                &[
                    Record::Item(Item::user("rollbackneedle")),
                    Record::Usage(Usage::default())
                ],
                2_000_000_000
            )
            .is_err()
    );
    assert_eq!(
        serde_json::to_value(f.sqlite.replay(1)?)?,
        serde_json::to_value(before)?
    );
    assert_eq!(f.sqlite.head(1)?, head);
    assert!(f.sqlite.search("rollbackneedle", &all())?.is_empty());
    Ok(())
}

#[test]
fn index_rebuild_recovers_tails_metadata_and_removes_deleted_sessions() -> Result<()> {
    let mut f = Fixture::new(2)?;
    let head = f.files.scan(1)?.len() as i64;
    f.files.append(
        1,
        head,
        &[Record::Item(Item::assistant("unindexedneedle"))],
        1_900_000_000,
    )?;
    assert!(
        f.indexed
            .replay(1)
            .unwrap_err()
            .to_string()
            .contains("stale")
    );
    f.files.rename(1, 0, Some("externalname"))?;
    std::fs::remove_file(f.files.path(2))?;
    f.indexed.rebuild()?;
    assert_loaded_equal(&f.files.load(1)?, &f.indexed.load(1)?);
    assert_eq!(f.indexed.search("externalname", &all())?.len(), 1);
    assert_eq!(f.indexed.search("unindexedneedle", &all())?.len(), 1);
    assert_eq!(f.indexed.list(&all())?.len(), 1);
    Ok(())
}

#[test]
fn corrupt_compaction_and_truncated_tail_follow_current_loader_policy() -> Result<()> {
    let mut f = Fixture::new(1)?;
    let path = f.files.path(1);
    let mut writer = std::fs::OpenOptions::new().append(true).open(&path)?;
    writeln!(
        writer,
        "{{\"kind\":\"compacted\",\"items\":[{{\"type\":\"unknown\"}}]}}"
    )?;
    write!(writer, "{{\"kind\":\"item\",\"ty")?;
    drop(writer);
    f.import(1)?;
    assert_loaded_equal(&f.files.load(1)?, &f.sqlite.load(1)?);
    assert_loaded_equal(&f.files.load(1)?, &f.indexed.load(1)?);
    let head = f.files.scan(1)?.len() as i64;
    f.indexed.append(
        1,
        head,
        &[Record::Item(Item::user("after interrupted write"))],
        1_900_000_000,
    )?;
    assert_loaded_equal(&f.files.load(1)?, &f.indexed.load(1)?);
    Ok(())
}

#[test]
fn legacy_opaque_provenance_matches_the_production_loader() -> Result<()> {
    let mut f = Fixture::new(1)?;
    let legacy =
        r#"{"kind":"item","type":"reasoning","text":"summary","raw":{"token":"old opaque value"}}"#;
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(f.files.path(1))?,
        "{legacy}"
    )?;
    f.import(1)?;
    assert_loaded_equal(&f.files.load(1)?, &f.sqlite.load(1)?);
    assert_loaded_equal(&f.files.load(1)?, &f.indexed.load(1)?);
    Ok(())
}

#[test]
fn reopen_and_rebuild_do_not_need_an_in_memory_transcript() -> Result<()> {
    let f = Fixture::new(2)?;
    let expected = f.files.load(1)?;
    let reopened = Sqlite::open(&f.sqlite.path, f.files.clone(), Mode::Payloads)?;
    assert_loaded_equal(&expected, &reopened.load(1)?);
    assert!(Sqlite::open(&f.sqlite.path, f.files.clone(), Mode::Offsets).is_err());
    let mut rebuilt = Sqlite::open(
        &f._dir.path().join("rebuilt.db"),
        f.files.clone(),
        Mode::Offsets,
    )?;
    rebuilt.rebuild()?;
    assert_loaded_equal(&expected, &rebuilt.load(1)?);
    assert!(rebuilt.load(999).is_err());
    assert!(f.files.load(999).is_err());
    Ok(())
}

#[test]
fn replay_reads_one_wal_snapshot_while_another_connection_appends() -> Result<()> {
    let f = Fixture::new(1)?;
    let path = f.sqlite.path.clone();
    let files = f.files.clone();
    let initial_head = f.sqlite.head(1)?;
    let writer = std::thread::spawn(move || -> Result<()> {
        let mut db = Sqlite::open(&path, files, Mode::Payloads)?;
        let mut head = initial_head;
        for n in 1..=30 {
            head = db.append(
                1,
                head,
                &[
                    Record::Item(Item::assistant(format!("concurrent-{n}"))),
                    Record::Usage(Usage {
                        input: 10_000 + n,
                        ..Default::default()
                    }),
                ],
                1_900_000_000,
            )?;
        }
        Ok(())
    });
    for _ in 0..100 {
        let replay = f.sqlite.replay(1)?;
        if let Some(Item::Message { text, .. }) = replay.items.last()
            && let Some(n) = text.strip_prefix("concurrent-")
        {
            assert_eq!(replay.cost.context, 10_000 + n.parse::<u64>()?);
        }
    }
    writer.join().unwrap()?;
    assert_eq!(f.sqlite.replay(1)?.cost.context, 10_030);
    Ok(())
}

#[test]
fn catalog_queries_seek_indexes_including_deep_project_keysets() -> Result<()> {
    let f = Fixture::new(8)?;
    let global = f
        .sqlite
        .query_plan(
            &Query {
                after: Some(fixture::info(5).key()),
                limit: 3,
                project: None,
            },
            None,
        )?
        .join("\n");
    assert!(global.contains("sessions_recent"), "{global}");
    assert!(!global.contains("TEMP B-TREE"), "{global}");
    let project = f
        .sqlite
        .query_plan(
            &Query {
                project: Some("/projects/project-01"),
                after: Some(fixture::info(5).key()),
                limit: 3,
            },
            None,
        )?
        .join("\n");
    assert!(project.contains("sessions_project"), "{project}");
    assert!(!project.contains("TEMP B-TREE"), "{project}");
    Ok(())
}
