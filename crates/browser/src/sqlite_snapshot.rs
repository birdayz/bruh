//! Best-effort live SQLite capture without opening or writing the source DB.
//!
//! Copy main/WAL to private staging, verify both against a second byte-for-byte
//! source read, then let SQLite validate and consolidate committed WAL pages.
//! Bounded retries fail closed. This is not a profile-wide transaction: stores,
//! IDB external blobs and in-memory state still require a clean source shutdown
//! for a reliable snapshot. SQLite never touches the personal profile's SHM.

use anyhow::{Context, Result, ensure};
use std::io::Read;
use std::path::{Path, PathBuf};

fn regular(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_file(),
                "SQLite snapshot input must be a regular file"
            );
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn sqlite(path: &Path) -> Result<bool> {
    // Firefox also ships unrelated databases requiring custom SQLite modules
    // (for example suggest.sqlite). Normalize only the supported auth stores.
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let auth = matches!(
        name,
        "cookies.sqlite"
            | "webappsstore.sqlite"
            | "storage.sqlite"
            | "permissions.sqlite"
            | "key4.db"
            | "cert9.db"
    ) || (name.ends_with(".sqlite")
        && matches!(
            path.parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str()),
            Some("ls" | "idb")
        ));
    if !auth || !regular(path)? {
        return Ok(false);
    }
    let mut header = [0; 16];
    let mut file = std::fs::File::open(path)?;
    Ok(file.read(&mut header)? == 16 && &header == b"SQLite format 3\0")
}

fn suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// A normalized database must not subsequently receive its old WAL/SHM/journal.
pub(crate) fn sidecar(path: &Path) -> Result<bool> {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(false);
    };
    for ending in ["-wal", "-shm", "-journal"] {
        if let Some(main) = name.strip_suffix(ending) {
            return sqlite(&path.with_file_name(main));
        }
    }
    Ok(false)
}

fn equal(a: &Path, b: &Path) -> Result<bool> {
    if !regular(a)? || !regular(b)? {
        return Ok(false);
    }
    let mut a = std::fs::File::open(a)?;
    let mut b = std::fs::File::open(b)?;
    let mut x = [0; 64 * 1024];
    let mut y = [0; 64 * 1024];
    loop {
        // read_exact-sized chunks via take/read_to_end would allocate; fill
        // each buffer so short file reads cannot create a false mismatch.
        let fill = |file: &mut std::fs::File, buf: &mut [u8]| -> std::io::Result<usize> {
            let mut n = 0;
            while n < buf.len() {
                let read = file.read(&mut buf[n..])?;
                if read == 0 {
                    break;
                }
                n += read;
            }
            Ok(n)
        };
        let n = fill(&mut a, &mut x)?;
        let m = fill(&mut b, &mut y)?;
        if n != m || x[..n] != y[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

pub(crate) fn copy(from: &Path, into: &Path) -> std::io::Result<u64> {
    if !sqlite(from).map_err(|error| std::io::Error::other(format!("{error:#}")))? {
        // Keep ordinary-file NotFound semantics for a disappearing live file.
        return std::fs::copy(from, into);
    }
    copy_inner(from, into).map_err(|error| std::io::Error::other(format!("{error:#}")))
}

// SQLite may silently ignore a malformed WAL and open an older valid main DB.
// Validate its current-generation prefix before allowing recovery in staging.
fn validate_wal(path: &Path) -> Result<()> {
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() == 0 {
        return Ok(());
    }
    let mut header = [0; 32];
    file.read_exact(&mut header)?;
    let be = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().unwrap());
    let magic = be(&header[..4]);
    ensure!(
        matches!(magic, 0x377f0682 | 0x377f0683),
        "invalid SQLite WAL header"
    );
    ensure!(
        be(&header[4..8]) == 3_007_000,
        "unsupported SQLite WAL version"
    );
    let page_size = be(&header[8..12]) as usize;
    ensure!(
        (512..=65536).contains(&page_size) && page_size.is_power_of_two(),
        "invalid SQLite WAL page size"
    );
    let checksum = |bytes: &[u8], mut state: [u32; 2]| {
        for pair in bytes.as_chunks::<8>().0 {
            let word = |bytes: &[u8]| {
                if magic == 0x377f0682 {
                    u32::from_le_bytes(bytes.try_into().unwrap())
                } else {
                    be(bytes)
                }
            };
            state[0] = state[0]
                .wrapping_add(word(&pair[..4]))
                .wrapping_add(state[1]);
            state[1] = state[1]
                .wrapping_add(word(&pair[4..]))
                .wrapping_add(state[0]);
        }
        state
    };
    let mut state = checksum(&header[..24], [0, 0]);
    ensure!(
        state == [be(&header[24..28]), be(&header[28..32])],
        "invalid SQLite WAL checksum"
    );
    let mut page = vec![0; page_size];
    loop {
        let mut frame = [0; 24];
        if file.read(&mut frame[..1])? == 0 {
            return Ok(());
        }
        file.read_exact(&mut frame[1..])?;
        // Recycled WAL files can retain old-generation frames after the current
        // valid prefix. SQLite stops at the first salt mismatch too.
        if frame[8..16] != header[16..24] {
            return Ok(());
        }
        ensure!(be(&frame[..4]) != 0, "invalid SQLite WAL page number");
        file.read_exact(&mut page)?;
        state = checksum(&page, checksum(&frame[..8], state));
        ensure!(
            state == [be(&frame[16..20]), be(&frame[20..24])],
            "invalid SQLite WAL frame checksum"
        );
    }
}

fn copy_inner(from: &Path, into: &Path) -> Result<u64> {
    for _ in 0..3 {
        let staging = crate::snapshot::temporary_dir(
            into.parent()
                .context("snapshot destination needs a parent")?,
            ".bruh-sqlite-",
        )?;
        let main = staging.path().join("input.sqlite");
        let wal = suffix(from, "-wal");
        let journal = suffix(from, "-journal");
        std::fs::copy(from, &main)?;
        let has_wal = regular(&wal)?;
        if has_wal {
            std::fs::copy(&wal, suffix(&main, "-wal"))?;
        }
        let has_journal = regular(&journal)?;
        if has_journal {
            std::fs::copy(&journal, suffix(&main, "-journal"))?;
        }
        // Compare content, not just size/mtime: same-size writes can otherwise
        // pass a stat check. No source value is included in any diagnostic.
        if !equal(from, &main)?
            || has_wal != regular(&wal)?
            || (has_wal && !equal(&wal, &suffix(&main, "-wal"))?)
            || has_journal != regular(&journal)?
            || (has_journal && !equal(&journal, &suffix(&main, "-journal"))?)
        {
            continue;
        }
        let result = (|| -> Result<()> {
            if has_wal {
                validate_wal(&suffix(&main, "-wal"))?;
            }
            // Read-write is safe here: recovery and SHM happen only in staging.
            // The staging copy is disposable, so it is never fsynced: one sync
            // per database was most of a large profile's clone time.
            let db = rusqlite::Connection::open(&main)?;
            db.execute_batch("PRAGMA synchronous=OFF")?;
            let valid: String = db.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
            ensure!(valid == "ok", "SQLite snapshot failed validation");
            if has_wal {
                let (busy, log, checkpointed): (i64, i64, i64) =
                    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })?;
                ensure!(
                    busy == 0 && log == checkpointed,
                    "SQLite snapshot WAL was not fully checkpointed"
                );
            }
            db.close().map_err(|(_, error)| error)?;
            Ok(())
        })();
        if result.is_err() {
            continue;
        }
        // Staging lives beside the destination, so this is a rename on one
        // filesystem; the consolidated main file carries every committed page.
        std::fs::rename(&main, into)?;
        return Ok(std::fs::metadata(into)?.len());
    }
    anyhow::bail!(
        "could not capture a stable, valid SQLite snapshot; close source Firefox cleanly and retry"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_wal_state_is_preserved_without_source_writes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("cookies.sqlite");
        let target = dir.path().join("copy.sqlite");
        let db = rusqlite::Connection::open(&source).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE auth (account TEXT, session TEXT); INSERT INTO auth VALUES ('remembered', 'valid-session');").unwrap();
        let main_before = std::fs::read(&source).unwrap();
        let wal_before = std::fs::read(suffix(&source, "-wal")).unwrap();
        let shm_before = std::fs::read(suffix(&source, "-shm")).unwrap();
        copy(&source, &target).unwrap();
        assert!(!suffix(&target, "-wal").exists());
        let copy_db = rusqlite::Connection::open(&target).unwrap();
        let session: String = copy_db
            .query_row("SELECT session FROM auth", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            session, "valid-session",
            "remembered account alone is not authentication"
        );
        assert_eq!(std::fs::read(&source).unwrap(), main_before);
        assert_eq!(std::fs::read(suffix(&source, "-wal")).unwrap(), wal_before);
        assert_eq!(std::fs::read(suffix(&source, "-shm")).unwrap(), shm_before);
        assert!(sidecar(&suffix(&source, "-wal")).unwrap());
    }

    #[test]
    fn same_size_changes_are_detected_and_corrupt_sqlite_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("cookies.sqlite");
        let b = dir.path().join("b");
        std::fs::write(&a, b"first").unwrap();
        std::fs::write(&b, b"other").unwrap();
        assert!(!equal(&a, &b).unwrap());
        std::fs::write(&a, [b"SQLite format 3\0".as_slice(), &[0; 100]].concat()).unwrap();
        assert!(copy(&a, &b).is_err());
        assert_eq!(std::fs::read(&b).unwrap(), b"other");
    }

    #[test]
    fn malformed_wal_never_silently_restores_an_older_session() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("cookies.sqlite");
        let target = dir.path().join("target.sqlite");
        let db = rusqlite::Connection::open(&source).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE auth (session TEXT); INSERT INTO auth VALUES ('old'); PRAGMA wal_checkpoint(TRUNCATE); UPDATE auth SET session='new';").unwrap();
        let wal = suffix(&source, "-wal");
        let valid = std::fs::read(&wal).unwrap();
        validate_wal(&wal).unwrap();
        for byte in [24, 32 + 24 + 10] {
            let mut corrupt = valid.clone();
            corrupt[byte] ^= 1;
            std::fs::write(&wal, &corrupt).unwrap();
            assert!(copy(&source, &target).is_err());
            assert!(!target.exists(), "invalid WAL must not publish stale auth");
        }
        let mut recycled = valid.clone();
        let mut old_frame = valid[32..].to_vec();
        old_frame[8] ^= 1; // Different generation: legitimate recycled tail.
        recycled.extend(old_frame);
        std::fs::write(&wal, &recycled).unwrap();
        validate_wal(&wal).unwrap();
        copy(&source, &target).unwrap();
        let session: String = rusqlite::Connection::open(&target)
            .unwrap()
            .query_row("SELECT session FROM auth", [], |row| row.get(0))
            .unwrap();
        assert_eq!(session, "new");
        let mut truncated = valid.clone();
        truncated.extend(&valid[32..32 + 25]);
        std::fs::write(&wal, truncated).unwrap();
        assert!(validate_wal(&wal).is_err());
        std::fs::write(&wal, valid).unwrap();
    }

    #[test]
    fn unrelated_sqlite_under_a_profile_ancestor_named_idb_is_not_normalized() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("idb/profile/suggest.sqlite");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(
            &source,
            [b"SQLite format 3\0".as_slice(), &[0; 100]].concat(),
        )
        .unwrap();
        assert!(!sqlite(&source).unwrap());
        copy(&source, &dir.path().join("target")).unwrap();
    }

    #[test]
    fn source_sidecar_symlinks_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("cookies.sqlite");
        let db = rusqlite::Connection::open(&source).unwrap();
        db.execute_batch("CREATE TABLE test (value TEXT);").unwrap();
        drop(db);
        std::os::unix::fs::symlink(&source, suffix(&source, "-wal")).unwrap();
        assert!(copy(&source, &dir.path().join("target.sqlite")).is_err());
    }
}
