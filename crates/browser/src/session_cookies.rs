//! Session cookies without session restore: never import tabs or history.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const SIDECAR: &str = "bruh-session-cookies.json";
const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default, Deserialize)]
struct Session {
    #[serde(default)]
    cookies: Vec<Value>,
    #[serde(default)]
    windows: Vec<Window>,
}

#[derive(Deserialize)]
struct Window {
    #[serde(default)]
    cookies: Vec<Value>,
}

/// Read regular files only, bounded before allocation. A disappearing live
/// snapshot is absent; all other errors leave the previous import intact.
fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("reading session-cookie file metadata"),
    };
    ensure!(
        meta.is_file(),
        "session-cookie source is not a regular file"
    );
    ensure!(
        meta.len() <= MAX_BYTES as u64,
        "session-cookie file is too large"
    );
    let file = std::fs::File::open(path).context("opening session-cookie file")?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "session-cookie file is too large");
    Ok(Some(bytes))
}

fn decode(bytes: &[u8]) -> Result<Session> {
    ensure!(
        bytes.starts_with(b"mozLz40\0") && bytes.len() >= 12,
        "invalid Firefox session header"
    );
    let size = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    ensure!(
        size <= MAX_BYTES,
        "Firefox session expands beyond the size limit"
    );
    let decoded = lz4_flex::decompress_size_prepended(&bytes[8..])
        .map_err(|_| anyhow::anyhow!("invalid compressed Firefox session"))?;
    // Serde errors can include input text: never propagate credential values.
    serde_json::from_slice(&decoded).map_err(|_| anyhow::anyhow!("invalid Firefox session JSON"))
}

fn cookie(value: &Value) -> Result<Option<Value>> {
    let c = value.as_object().context("invalid session cookie")?;
    if c.get("isPartitioned").and_then(Value::as_bool) == Some(true) {
        return Ok(None);
    }
    if let Some(attrs) = c.get("originAttributes") {
        let attrs = attrs
            .as_object()
            .context("invalid cookie origin attributes")?;
        // Do not leak a container/partition/private cookie into another context.
        if attrs.values().any(|v| {
            !matches!(v, Value::String(s) if s.is_empty()) && v != &json!(0) && v != &json!(false)
        }) {
            return Ok(None);
        }
    }
    let field = |key| {
        c.get(key)
            .and_then(Value::as_str)
            .context("missing session-cookie string field")
    };
    let host = field("host")?;
    ensure!(!host.is_empty(), "empty session-cookie host");
    let same_site = match c.get("sameSite").and_then(Value::as_u64).unwrap_or(256) {
        0 => Some("none"),
        1 => Some("lax"),
        2 => Some("strict"),
        256 => None,
        _ => bail!("unsupported session-cookie SameSite"),
    };
    let mut cookie = json!({
        "name": field("name")?,
        "value": {"type": "string", "value": field("value")?},
        "domain": host,
        "path": c.get("path").and_then(Value::as_str).unwrap_or("/"),
        "secure": c.get("secure").and_then(Value::as_bool).unwrap_or(false),
        "httpOnly": c.get("httponly").and_then(Value::as_bool).unwrap_or(false),
    });
    if let Some(same_site) = same_site {
        cookie["sameSite"] = json!(same_site);
    }
    Ok(Some(cookie))
}

pub(crate) fn import(from: &Path, into: &Path, copied: &mut crate::profiles::Copied) -> Result<()> {
    let backups = from.join("sessionstore-backups");
    if let Ok(meta) = std::fs::symlink_metadata(&backups) {
        ensure!(
            !meta.file_type().is_symlink(),
            "session backups must not be a symlink"
        );
    }
    let mut sources = Vec::new();
    for path in [
        from.join("sessionstore.jsonlz4"),
        backups.join("recovery.jsonlz4"),
    ] {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                ensure!(meta.is_file(), "session snapshot is not a regular file");
                sources.push((meta.modified()?, path));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("reading session snapshot metadata"),
        }
    }
    sources.sort_by_key(|a| std::cmp::Reverse(a.0));
    let Some((_, path)) = sources.first() else {
        return Ok(());
    };
    let Some(bytes) = read(path)? else {
        return Ok(());
    };
    let session = decode(&bytes)?;
    let mut cookies = Vec::new();
    for value in session
        .cookies
        .into_iter()
        .chain(session.windows.into_iter().flat_map(|w| w.cookies))
    {
        match cookie(&value)? {
            Some(cookie) => cookies.push(cookie),
            None => copied.skipped_session_cookies += 1,
        }
    }
    copied.session_cookies = cookies.len();
    let bytes = serde_json::to_vec(&cookies)?;
    let path = into.join(SIDECAR);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    options.open(path)?.write_all(&bytes)?;
    copied.files += 1;
    copied.bytes += bytes.len() as u64;
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CookieIdentity {
    host: String,
    name: String,
    path: String,
}

impl CookieIdentity {
    fn from_saved(cookie: &Value) -> Result<Self> {
        let field = |name| {
            cookie[name]
                .as_str()
                .map(str::to_owned)
                .context("invalid imported session-cookie identity; reimport the browser profile")
        };
        Ok(Self {
            host: field("domain")?,
            name: field("name")?,
            path: field("path")?,
        })
    }
}

struct PersistentCookies {
    db: rusqlite::Connection,
    now: i64,
}

fn copied_db_error() -> anyhow::Error {
    anyhow::anyhow!(
        "could not inspect copied Firefox cookie database; reimport the browser profile"
    )
}

impl PersistentCookies {
    /// Inspect only the private, normalized clone, before Firefox opens it.
    /// Firefox's schema-15 migration multiplies expiry by 1000: versions 6–15
    /// use seconds, 16–17 milliseconds. Never infer units from a timestamp's size.
    /// https://hg.mozilla.org/releases/mozilla-release/raw-file/a80bd15ddee3b4bf3679aeba340e9d2db933c467/netwerk/cookie/CookiePersistentStorage.cpp
    fn open(profile: &Path, now: SystemTime) -> Result<Option<Self>> {
        let path = profile.join("cookies.sqlite");
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(
                meta.is_file(),
                "copied cookie database is not a regular file"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(copied_db_error()),
        }
        let db = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|_| copied_db_error())?;
        let version: i32 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|_| copied_db_error())?;
        // An empty database (a zero-byte file Firefox left behind after
        // discarding a corrupt one) holds no persistent cookie: Firefox creates
        // its schema on open, so nothing can collide with a saved cookie.
        if version == 0 {
            let objects: i64 = db
                .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
                .map_err(|_| copied_db_error())?;
            if objects == 0 {
                return Ok(None);
            }
        }
        let elapsed = now
            .duration_since(UNIX_EPOCH)
            .context("system clock is before the Unix epoch")?;
        let now = match version {
            6..=15 => i64::try_from(elapsed.as_secs()),
            16..=17 => i64::try_from(elapsed.as_millis()),
            _ => bail!("unsupported copied Firefox cookie database schema {version}; this Bruh version cannot safely restore its saved session cookies"),
        }
        .context("system clock exceeds the cookie timestamp range")?;
        Ok(Some(Self { db, now }))
    }

    fn contains(&self, identity: &CookieIdentity) -> Result<bool> {
        // Default origin attributes serialize to exactly the empty suffix.
        // BiDi getCookies cannot distinguish its untagged partitioned results;
        // do not let an isolated cookie suppress a default-context restoration.
        // Read no values, and never open the original source profile here.
        let mut query = self
            .db
            .prepare_cached(
                "SELECT expiry FROM moz_cookies WHERE host = ?1 AND name = ?2 \
                 AND path = ?3 AND originAttributes = ''",
            )
            .map_err(|_| copied_db_error())?;
        let mut rows = query
            .query(rusqlite::params![
                identity.host,
                identity.name,
                identity.path
            ])
            .map_err(|_| copied_db_error())?;
        let mut found = false;
        while let Some(row) = rows.next().map_err(|_| copied_db_error())? {
            let expiry: i64 = row.get(0).map_err(|_| copied_db_error())?;
            found |= expiry > self.now;
        }
        Ok(found)
    }
}

pub(crate) fn load(profile: &Path) -> Result<Vec<Value>> {
    load_at(profile, SystemTime::now())
}

fn load_at(profile: &Path, now: SystemTime) -> Result<Vec<Value>> {
    let Some(bytes) = read(&profile.join(SIDECAR))? else {
        return Ok(Vec::new());
    };
    let cookies: Vec<Value> = serde_json::from_slice(&bytes).map_err(|_| {
        anyhow::anyhow!("invalid imported session cookies; reimport the browser profile")
    })?;
    if cookies.is_empty() {
        return Ok(cookies);
    }
    let persistent = PersistentCookies::open(profile, now)?;
    let mut seen = HashSet::new();
    let mut restored = Vec::new();
    for cookie in cookies {
        let identity = CookieIdentity::from_saved(&cookie)?;
        if !seen.insert(identity.clone()) {
            continue;
        }
        if let Some(persistent) = &persistent
            && persistent.contains(&identity)?
        {
            continue;
        }
        restored.push(cookie);
    }
    // Match Firefox's native session restore: existing cookies win, then the
    // first saved identity wins. A persistent cookie expiring between this check
    // and Firefox startup conservatively suppresses its saved counterpart.
    Ok(restored)
}

pub(crate) async fn restore(
    client: &crate::bidi::Client,
    cookies: Vec<Value>,
) -> Result<Option<String>> {
    let mut skipped = 0usize;
    for cookie in cookies {
        match client
            .call(
                "storage.setCookie",
                json!({
                    "cookie": cookie,
                    "partition": {"type": "storageKey", "userContext": "default"},
                }),
            )
            .await
        {
            Ok(_) => {}
            Err(err) if err.is::<crate::bidi::ProtocolError>() => {
                skipped += 1;
            }
            Err(err) => return Err(err),
        }
    }
    Ok((skipped > 0)
        .then(|| format!("skipped {skipped} imported session cookie(s) refused by Firefox")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(value: Value) -> Vec<u8> {
        let mut bytes = b"mozLz40\0".to_vec();
        bytes.extend(lz4_flex::compress_prepend_size(
            &serde_json::to_vec(&value).unwrap(),
        ));
        bytes
    }

    fn fixture() -> Value {
        json!({"host":"git.example.test", "name":"_gitlab_session", "value":"fixture-secret", "path":"/", "secure":true, "httponly":true, "sameSite":1,
            "originAttributes":{"userContextId":0,"privateBrowsingId":0,"partitionKey":"","firstPartyDomain":""}})
    }

    const NOW_SECONDS: i64 = 2_000_000_000;

    fn now() -> SystemTime {
        UNIX_EPOCH + std::time::Duration::from_secs(NOW_SECONDS as u64)
    }

    fn saved(host: &str, name: &str, path: &str, value: &str) -> Value {
        json!({"domain":host, "name":name, "path":path,
            "value":{"type":"string", "value":value}, "secure":true,
            "httpOnly":true, "sameSite":"lax"})
    }

    fn write_saved(profile: &Path, cookies: &[Value]) {
        std::fs::write(profile.join(SIDECAR), serde_json::to_vec(cookies).unwrap()).unwrap();
    }

    fn database(profile: &Path, version: i32) -> rusqlite::Connection {
        let db = rusqlite::Connection::open(profile.join("cookies.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE moz_cookies (host TEXT NOT NULL, name TEXT NOT NULL, \
             path TEXT NOT NULL, originAttributes TEXT NOT NULL, expiry INTEGER NOT NULL, \
             value TEXT NOT NULL, UNIQUE(host, name, path, originAttributes));",
        )
        .unwrap();
        db.pragma_update(None, "user_version", version).unwrap();
        db
    }

    fn persistent(
        db: &rusqlite::Connection,
        host: &str,
        name: &str,
        path: &str,
        attrs: &str,
        expiry: i64,
    ) {
        db.execute(
            "INSERT INTO moz_cookies (host, name, path, originAttributes, expiry, value) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![host, name, path, attrs, expiry, "persistent-fixture-secret"],
        )
        .unwrap();
    }

    #[test]
    fn live_persistent_identity_wins_for_supported_expiry_schemas_without_writes() {
        for version in [6, 15, 16, 17] {
            let profile = tempfile::tempdir().unwrap();
            let db = database(profile.path(), version);
            let units = if version < 16 { 1 } else { 1000 };
            persistent(
                &db,
                ".auth.example.test",
                "session",
                "/",
                "",
                (NOW_SECONDS + 30) * units,
            );
            // The guard has no reason to select or decode a cookie's value.
            db.execute("UPDATE moz_cookies SET value = x'FF'", [])
                .unwrap();
            drop(db);
            let stale = saved(".auth.example.test", "session", "/", "stale-login");
            let missing = saved(".auth.example.test", "other", "/", "session-only");
            write_saved(profile.path(), &[stale, missing.clone()]);
            let db_before = std::fs::read(profile.path().join("cookies.sqlite")).unwrap();
            let saved_before = std::fs::read(profile.path().join(SIDECAR)).unwrap();

            assert_eq!(load_at(profile.path(), now()).unwrap(), vec![missing]);
            assert_eq!(
                std::fs::read(profile.path().join("cookies.sqlite")).unwrap(),
                db_before
            );
            assert_eq!(
                std::fs::read(profile.path().join(SIDECAR)).unwrap(),
                saved_before
            );
        }
    }

    #[test]
    fn expired_persistent_rows_do_not_suppress_saved_cookies() {
        for version in [15, 16, 17] {
            let profile = tempfile::tempdir().unwrap();
            let db = database(profile.path(), version);
            let units = if version < 16 { 1 } else { 1000 };
            let expired = saved("auth.example.test", "expired", "/", "restore");
            let boundary = saved("auth.example.test", "boundary", "/", "restore");
            let live = saved("auth.example.test", "live", "/", "do-not-restore");
            for (name, expiry) in [
                ("expired", NOW_SECONDS * units - 1),
                ("boundary", NOW_SECONDS * units),
                ("live", NOW_SECONDS * units + 1),
            ] {
                persistent(&db, "auth.example.test", name, "/", "", expiry);
            }
            drop(db);
            write_saved(profile.path(), &[expired.clone(), boundary.clone(), live]);
            assert_eq!(
                load_at(profile.path(), now()).unwrap(),
                vec![expired, boundary]
            );
        }
    }

    #[test]
    fn only_exact_default_host_name_and_path_suppress_restoration() {
        let profile = tempfile::tempdir().unwrap();
        let db = database(profile.path(), 17);
        persistent(
            &db,
            ".auth.example.test",
            "session",
            "/",
            "",
            (NOW_SECONDS + 30) * 1000,
        );
        let exact = saved(".auth.example.test", "session", "/", "stale");
        let mut expected = vec![
            saved("auth.example.test", "session", "/", "host-only"),
            saved(".auth.example.test", "session", "/other", "other-path"),
            saved(".auth.example.test", "other", "/", "other-name"),
        ];
        for (name, attrs) in [
            ("container", "^userContextId=2"),
            ("private", "^privateBrowsingId=1"),
            ("partitioned", "^partitionKey=%28https%2Cexample.test%29"),
            ("firstparty", "^firstPartyDomain=example.test"),
            ("explicit-zero", "^userContextId=0"),
        ] {
            persistent(
                &db,
                ".auth.example.test",
                name,
                "/",
                attrs,
                (NOW_SECONDS + 30) * 1000,
            );
            expected.push(saved(".auth.example.test", name, "/", "default-context"));
        }
        drop(db);
        let mut cookies = vec![exact];
        cookies.extend(expected.clone());
        write_saved(profile.path(), &cookies);
        assert_eq!(load_at(profile.path(), now()).unwrap(), expected);
    }

    #[test]
    fn duplicate_saved_identities_are_first_wins_without_flattening_hosts_or_paths() {
        let profile = tempfile::tempdir().unwrap();
        let first = saved(".auth.example.test", "session", "/", "first");
        let second = saved(".auth.example.test", "session", "/", "second");
        let host = saved("auth.example.test", "session", "/", "host-only");
        let path = saved(".auth.example.test", "session", "/other", "other-path");
        write_saved(
            profile.path(),
            &[first.clone(), second, host.clone(), path.clone()],
        );
        assert_eq!(
            load_at(profile.path(), now()).unwrap(),
            vec![first, host, path]
        );
        assert!(!profile.path().join("cookies.sqlite").exists());
    }

    #[test]
    fn root_cookie_precedes_duplicate_window_cookie() {
        let from = tempfile::tempdir().unwrap();
        let into = tempfile::tempdir().unwrap();
        let first = fixture();
        let mut second = first.clone();
        second["value"] = json!("later-window-cookie");
        std::fs::write(
            from.path().join("sessionstore.jsonlz4"),
            encoded(json!({"cookies":[first], "windows":[{"cookies":[second]}]})),
        )
        .unwrap();
        import(from.path(), into.path(), &mut Default::default()).unwrap();
        let cookies = load(into.path()).unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0]["value"]["value"], "fixture-secret");
    }

    #[test]
    fn missing_or_empty_sidecar_does_not_inspect_the_cookie_database() {
        for corrupt in [false, true] {
            let profile = tempfile::tempdir().unwrap();
            if corrupt {
                std::fs::write(profile.path().join("cookies.sqlite"), b"fixture-secret").unwrap();
            } else {
                drop(database(profile.path(), 18));
            }
            assert!(load(profile.path()).unwrap().is_empty());
            write_saved(profile.path(), &[]);
            assert!(load(profile.path()).unwrap().is_empty());
        }
    }

    #[test]
    fn an_empty_cookie_database_has_no_persistent_cookie_to_win() {
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(profile.path().join("cookies.sqlite"), b"").unwrap();
        let cookie = saved("auth.example.test", "session", "/", "fixture-secret");
        write_saved(profile.path(), std::slice::from_ref(&cookie));
        assert_eq!(load_at(profile.path(), now()).unwrap(), vec![cookie]);
        assert!(
            std::fs::read(profile.path().join("cookies.sqlite"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn unknown_or_invalid_cookie_databases_fail_without_echoing_credentials() {
        for version in [0, 5, 18] {
            let profile = tempfile::tempdir().unwrap();
            drop(database(profile.path(), version));
            write_saved(
                profile.path(),
                &[saved("auth.example.test", "session", "/", "fixture-secret")],
            );
            let error = load_at(profile.path(), now()).unwrap_err();
            let report = format!("{error:#}");
            assert!(report.contains("unsupported copied Firefox cookie database schema"));
            assert!(report.contains("this Bruh version cannot safely restore"));
            assert!(!report.contains("reimport"));
            assert!(!report.contains("fixture-secret"));
        }
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(profile.path().join("cookies.sqlite"), b"fixture-secret").unwrap();
        write_saved(
            profile.path(),
            &[saved("auth.example.test", "session", "/", "fixture-secret")],
        );
        let report = format!("{:#}", load_at(profile.path(), now()).unwrap_err());
        assert!(report.contains("could not inspect copied Firefox cookie database"));
        assert!(!report.contains("fixture-secret"));
    }

    #[test]
    fn malformed_cookie_schema_or_expiry_fails_without_echoing_credentials() {
        for missing_column in [false, true] {
            let profile = tempfile::tempdir().unwrap();
            let db = database(profile.path(), 15);
            if missing_column {
                db.execute_batch("ALTER TABLE moz_cookies DROP COLUMN expiry")
                    .unwrap();
            } else {
                persistent(
                    &db,
                    "auth.example.test",
                    "session",
                    "/",
                    "",
                    NOW_SECONDS + 1,
                );
                db.execute("UPDATE moz_cookies SET expiry = 'fixture-secret'", [])
                    .unwrap();
            }
            drop(db);
            write_saved(
                profile.path(),
                &[saved("auth.example.test", "session", "/", "fixture-secret")],
            );
            let report = format!("{:#}", load_at(profile.path(), now()).unwrap_err());
            assert!(report.contains("could not inspect copied Firefox cookie database"));
            assert!(!report.contains("fixture-secret"));
        }
    }

    #[test]
    fn normalized_committed_wal_cookie_takes_precedence_without_source_writes() {
        let source = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let db = database(source.path(), 15);
        persistent(
            &db,
            "auth.example.test",
            "session",
            "/",
            "",
            NOW_SECONDS - 1,
        );
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        db.execute("UPDATE moz_cookies SET expiry = ?1", [NOW_SECONDS + 30])
            .unwrap();
        let original = ["cookies.sqlite", "cookies.sqlite-wal", "cookies.sqlite-shm"]
            .map(|name| std::fs::read(source.path().join(name)).unwrap());
        crate::sqlite_snapshot::copy(
            &source.path().join("cookies.sqlite"),
            &profile.path().join("cookies.sqlite"),
        )
        .unwrap();
        write_saved(
            profile.path(),
            &[saved("auth.example.test", "session", "/", "stale-login")],
        );
        assert!(load_at(profile.path(), now()).unwrap().is_empty());
        for (name, before) in ["cookies.sqlite", "cookies.sqlite-wal", "cookies.sqlite-shm"]
            .into_iter()
            .zip(original)
        {
            assert_eq!(std::fs::read(source.path().join(name)).unwrap(), before);
        }
    }

    #[test]
    fn extracts_only_cookies_without_history_or_persistent_expiry() {
        let from = tempfile::tempdir().unwrap();
        let into = tempfile::tempdir().unwrap();
        std::fs::write(from.path().join("sessionstore.jsonlz4"), encoded(json!({"cookies":[fixture()], "windows":[{"tabs":[{"url":"private-history-marker"}]}], "_closedWindows":[{"cookies":[fixture()]}]}))).unwrap();
        let mut copied = crate::profiles::Copied::default();
        import(from.path(), into.path(), &mut copied).unwrap();
        let cookies = load(into.path()).unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(copied.session_cookies, 1);
        assert_eq!(cookies[0]["httpOnly"], true);
        assert_eq!(cookies[0]["secure"], true);
        assert_eq!(cookies[0]["sameSite"], "lax");
        assert!(cookies[0].get("expiry").is_none());
        let text = std::fs::read_to_string(into.path().join(SIDECAR)).unwrap();
        assert!(!text.contains("private-history-marker"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(into.path().join(SIDECAR))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn does_not_flatten_container_private_or_partitioned_cookies() {
        for (key, value) in [
            ("userContextId", json!(1)),
            ("privateBrowsingId", json!(1)),
            ("partitionKey", json!("(https,example.test)")),
            ("firstPartyDomain", json!("example.test")),
        ] {
            let mut c = fixture();
            c["originAttributes"][key] = value;
            assert!(cookie(&c).unwrap().is_none());
        }
        assert!(cookie(&fixture()).unwrap().is_some());
    }

    #[test]
    fn corrupt_or_oversized_sessions_fail_without_echoing_credentials() {
        assert!(decode(b"garbage").is_err());
        let mut huge = b"mozLz40\0".to_vec();
        huge.extend(u32::MAX.to_le_bytes());
        assert!(decode(&huge).is_err());
        let mut bad = b"mozLz40\0".to_vec();
        bad.extend(lz4_flex::compress_prepend_size(b"fixture-secret"));
        assert!(
            !decode(&bad)
                .err()
                .unwrap()
                .to_string()
                .contains("fixture-secret")
        );
    }

    #[test]
    fn newer_empty_recovery_does_not_resurrect_old_cookies() {
        use std::fs::FileTimes;
        use std::time::{Duration, SystemTime};
        let from = tempfile::tempdir().unwrap();
        let into = tempfile::tempdir().unwrap();
        let old = from.path().join("sessionstore.jsonlz4");
        std::fs::write(&old, encoded(json!({"cookies":[fixture()]}))).unwrap();
        std::fs::File::open(old)
            .unwrap()
            .set_times(
                FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            )
            .unwrap();
        std::fs::create_dir(from.path().join("sessionstore-backups")).unwrap();
        std::fs::write(
            from.path().join("sessionstore-backups/recovery.jsonlz4"),
            encoded(json!({"cookies":[]})),
        )
        .unwrap();
        import(from.path(), into.path(), &mut Default::default()).unwrap();
        assert!(load(into.path()).unwrap().is_empty());
    }
    #[test]
    fn malformed_snapshot_preserves_previous_base_and_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let base = dir.path().join("base");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&base).unwrap();
        std::fs::write(source.join("prefs.js"), "// source").unwrap();
        std::fs::write(base.join("prefs.js"), "// previous").unwrap();
        std::fs::write(
            source.join("sessionstore.jsonlz4"),
            b"invalid fixture-secret",
        )
        .unwrap();
        let err = crate::profiles::copy_into(&source, &base).unwrap_err();
        assert!(!err.to_string().contains("fixture-secret"));
        assert_eq!(
            std::fs::read_to_string(base.join("prefs.js")).unwrap(),
            "// previous"
        );
        assert_eq!(
            std::fs::read_to_string(source.join("prefs.js")).unwrap(),
            "// source"
        );
    }

    #[test]
    fn window_cookies_are_supported_and_skipped_contexts_are_reported() {
        let from = tempfile::tempdir().unwrap();
        let into = tempfile::tempdir().unwrap();
        let mut isolated = fixture();
        isolated["originAttributes"]["userContextId"] = json!(2);
        std::fs::write(
            from.path().join("sessionstore.jsonlz4"),
            encoded(json!({"windows":[{"cookies":[fixture(),isolated]}]})),
        )
        .unwrap();
        let mut copied = crate::profiles::Copied::default();
        import(from.path(), into.path(), &mut copied).unwrap();
        assert_eq!(copied.session_cookies, 1);
        assert_eq!(copied.skipped_session_cookies, 1);
    }

    #[cfg(unix)]
    #[test]
    fn session_snapshot_symlinks_are_not_followed() {
        let from = tempfile::tempdir().unwrap();
        let into = tempfile::tempdir().unwrap();
        let target = from.path().join("elsewhere");
        std::fs::write(&target, encoded(json!({"cookies":[fixture()]}))).unwrap();
        std::os::unix::fs::symlink(target, from.path().join("sessionstore.jsonlz4")).unwrap();
        assert!(import(from.path(), into.path(), &mut Default::default()).is_err());
    }
    #[test]
    fn unset_samesite_is_not_changed_to_explicit_none() {
        let mut c = fixture();
        c["sameSite"] = json!(256);
        assert!(cookie(&c).unwrap().unwrap().get("sameSite").is_none());
        c["isPartitioned"] = json!(true);
        assert!(cookie(&c).unwrap().is_none());
    }

    struct MockSink(tokio::sync::mpsc::UnboundedSender<String>);
    struct MockSource(tokio::sync::mpsc::UnboundedReceiver<String>);

    #[async_trait::async_trait]
    impl crate::bidi::Sink for MockSink {
        async fn send(&mut self, text: String) -> Result<()> {
            self.0
                .send(text)
                .map_err(|_| anyhow::anyhow!("peer closed"))
        }
    }

    #[async_trait::async_trait]
    impl crate::bidi::Source for MockSource {
        async fn recv(&mut self) -> Result<Option<crate::bidi::Inbound>> {
            Ok(self.0.recv().await.map(crate::bidi::Inbound::Text))
        }
    }

    #[tokio::test]
    async fn restore_skips_protocol_refused_cookies_and_keeps_transport_errors_fatal() {
        let (to_peer_tx, mut to_peer_rx) = tokio::sync::mpsc::unbounded_channel();
        let (to_client_tx, to_client_rx) = tokio::sync::mpsc::unbounded_channel();
        let client = crate::bidi::Client::spawn(MockSink(to_peer_tx), MockSource(to_client_rx));

        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let raw = to_peer_rx.recv().await.unwrap();
                let msg: Value = serde_json::from_str(&raw).unwrap();
                let id = msg["id"].as_u64().unwrap();
                let name = msg["params"]["cookie"]["name"]
                    .as_str()
                    .unwrap()
                    .to_string();
                seen.push(name.clone());
                let reply = if name == "bad_cookie" {
                    json!({
                        "type": "error",
                        "id": id,
                        "error": "unable to set cookie",
                        "message": "Invalid SameSite value",
                    })
                } else {
                    json!({ "type": "success", "id": id, "result": {} })
                };
                to_client_tx.send(reply.to_string()).unwrap();
            }
            // Third cookie: drop the channel to simulate a transport failure.
            let _ = to_peer_rx.recv().await;
            drop(to_client_tx);
            seen
        });

        let cookies = vec![
            saved("a.example.test", "bad_cookie", "/", "secret-bad"),
            saved("b.example.test", "good_cookie", "/", "secret-good"),
        ];
        let note = restore(&client, cookies).await.unwrap();
        assert_eq!(
            note.as_deref(),
            Some("skipped 1 imported session cookie(s) refused by Firefox")
        );

        let err = restore(
            &client,
            vec![saved("c.example.test", "after_close", "/", "secret")],
        )
        .await
        .unwrap_err();
        assert!(!err.is::<crate::bidi::ProtocolError>(), "{err}");
        assert_eq!(server.await.unwrap(), ["bad_cookie", "good_cookie"]);
    }
}
