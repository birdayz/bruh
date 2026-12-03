use std::io::Write;

use anyhow::Result;
use bruh_session_store_prototype::{Jsonl, Mode, Query, Record, SessionStore, Sqlite, fixture};

#[test]
fn wrong_ranges_and_wrong_record_kinds_are_errors_not_empty_replays() -> Result<()> {
    let dir = tempfile::TempDir::new()?;
    let files = Jsonl::new(dir.path())?;
    files.create(&fixture::info(1), &fixture::records(1, 1, 32, false, 0))?;
    let mut db = Sqlite::open(&dir.path().join("index.db"), files.clone(), Mode::Offsets)?;
    db.rebuild()?;
    db.connection.execute(
        "UPDATE records SET byte_offset=9223372036854775807 WHERE session_id=1 AND seq=1",
        [],
    )?;
    assert!(db.replay(1).is_err());
    db.rebuild()?;
    db.connection
        .execute("UPDATE records SET kind='item' WHERE kind='usage'", [])?;
    assert!(db.replay(1).is_err());
    Ok(())
}

#[test]
fn metadata_revision_lag_is_detected_even_without_a_journal_append() -> Result<()> {
    let dir = tempfile::TempDir::new()?;
    let mut files = Jsonl::new(dir.path())?;
    files.create(&fixture::info(1), &fixture::records(1, 1, 32, false, 0))?;
    let mut db = Sqlite::open(&dir.path().join("index.db"), files.clone(), Mode::Offsets)?;
    db.rebuild()?;
    files.rename(1, 0, Some("changedoutside"))?;
    assert!(db.replay(1).is_err());
    db.rebuild()?;
    assert_eq!(
        db.search(
            "changedoutside",
            &Query {
                limit: 10,
                ..Default::default()
            }
        )?
        .len(),
        1
    );
    Ok(())
}

#[test]
fn valid_unterminated_records_survive_reindex_and_a_later_append() -> Result<()> {
    let dir = tempfile::TempDir::new()?;
    let files = Jsonl::new(dir.path())?;
    files.create(&fixture::info(1), &[])?;
    let record = Record::Item(bruh_core::Item::user("unterminated but valid JSON"));
    std::fs::OpenOptions::new()
        .append(true)
        .open(files.path(1))?
        .write_all(&serde_json::to_vec(&record)?)?;
    let mut db = Sqlite::open(&dir.path().join("index.db"), files.clone(), Mode::Offsets)?;
    db.rebuild()?;
    assert_eq!(db.replay(1)?.items, files.replay(1)?.items);
    db.append(
        1,
        1,
        &[Record::Item(bruh_core::Item::assistant("next"))],
        1_900_000_000,
    )?;
    assert_eq!(db.replay(1)?.items, files.replay(1)?.items);
    assert_eq!(db.replay(1)?.items.len(), 2);
    Ok(())
}
