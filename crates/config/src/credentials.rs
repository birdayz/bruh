//! Provider keys entered in setup (docs/specs/setup.md): one owner-only file
//! beside `config.yaml`, which agents read and people share.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use bruh_core::provider::ProviderId;
use serde::{Deserialize, Serialize};

use crate::schema::{
    Config, config_lock_path, config_write_lock, default_path, load, write_private,
};

const VERSION: u32 = 1;

/// The keys by the instance they belong to. No `Debug`: they are secrets.
#[derive(Clone, Default)]
pub struct StoredKeys(BTreeMap<ProviderId, String>);

impl StoredKeys {
    pub fn iter(&self) -> impl Iterator<Item = (&ProviderId, &str)> {
        self.0.iter().map(|(id, key)| (id, key.as_str()))
    }

    /// These keys with `id`'s replaced or, for `None`, without it.
    pub fn with(mut self, id: &ProviderId, key: Option<&str>) -> Self {
        match key {
            Some(key) => self.0.insert(id.clone(), key.to_string()),
            None => self.0.remove(id),
        };
        self
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    keys: BTreeMap<String, String>,
}

pub fn credentials_path() -> PathBuf {
    default_path().with_file_name("credentials.json")
}

/// The caller may have read its settings long before constructing providers.
/// Never pair that snapshot with keys saved for different server addresses.
pub fn load_startup_keys(config_path: &Path, startup: &Config) -> Result<StoredKeys> {
    read_startup_keys(config_path, startup, load_keys)
}

fn read_startup_keys(
    config_path: &Path,
    startup: &Config,
    keys: impl Fn(&Path) -> Result<StoredKeys>,
) -> Result<StoredKeys> {
    let path = config_path.with_file_name("credentials.json");
    let read = || {
        ensure!(
            load(config_path)?.providers == startup.providers,
            "provider settings changed during startup; restart to use stored keys"
        );
        keys(&path)
    };
    // Writers create the lock before either write and never unlink it. A
    // first writer racing a read forces a second read under that lock.
    let lock = config_lock_path(config_path);
    if !lock.try_exists()? {
        let snapshot = read();
        if !lock.try_exists()? {
            return snapshot;
        }
    }
    let file = std::fs::File::open(lock)?;
    file.lock_shared()?;
    read()
}

/// The stored keys; none when there is no file.
pub fn load_keys(path: &Path) -> Result<StoredKeys> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StoredKeys::default());
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    // serde's message can quote the value it stopped at, which may be a key.
    let file: File = serde_json::from_slice(&bytes)
        .ok()
        .with_context(|| format!("{} is not a credentials file", path.display()))?;
    ensure!(
        file.version == VERSION,
        "{} has version {}, not {VERSION}",
        path.display(),
        file.version
    );
    let keys = file
        .keys
        .into_iter()
        .map(|(id, key)| Ok((id.parse::<ProviderId>()?, key)))
        .collect::<Result<_>>()
        .with_context(|| format!("read {}", path.display()))?;
    Ok(StoredKeys(keys))
}

/// Store `key` for `id`, or remove the one it has; whether the file changed.
/// A file that cannot be read is an error, never overwritten.
pub fn save_key(path: &Path, id: &ProviderId, key: Option<&str>) -> Result<bool> {
    id.validate()?;
    let _lock = config_write_lock(path)?;
    let mut keys = load_keys(path)?.0;
    let before = match key {
        Some(key) => keys.insert(id.clone(), key.to_string()),
        None => keys.remove(id),
    };
    if before.as_deref() == key {
        return Ok(false);
    }
    let file = File {
        version: VERSION,
        keys: keys
            .into_iter()
            .map(|(id, key)| (id.to_string(), key))
            .collect(),
    };
    let mut bytes = serde_json::to_vec_pretty(&file)?;
    bytes.push(b'\n');
    write_private(path, &bytes)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> ProviderId {
        ProviderId::new("fixture", name)
    }

    fn stored(path: &Path) -> Vec<(String, String)> {
        load_keys(path)
            .unwrap()
            .iter()
            .map(|(id, key)| (id.to_string(), key.to_string()))
            .collect()
    }

    #[test]
    fn keys_are_kept_per_instance_in_an_owner_only_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        assert!(stored(&path).is_empty());
        assert!(!save_key(&path, &id("one"), None).unwrap());
        assert!(!path.exists(), "removing nothing writes nothing");
        assert!(save_key(&path, &id("one"), Some("first")).unwrap());
        assert!(save_key(&path, &id("two"), Some("second")).unwrap());
        assert!(!save_key(&path, &id("two"), Some("second")).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(save_key(&path, &id("one"), None).unwrap());
        assert_eq!(stored(&path), [("fixture/two".into(), "second".into())]);
    }

    #[test]
    fn startup_needs_no_write_access_or_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        let path = dir.path().join("credentials.json");
        std::fs::write(&path, r#"{"version":1,"keys":{"fixture/one":"key"}}"#).unwrap();
        let keys = load_startup_keys(&config, &Config::default()).unwrap();
        assert_eq!(keys.iter().next(), Some((&id("one"), "key")));
        assert!(!config_lock_path(&config).exists());
    }

    #[test]
    fn first_writer_between_startup_reads_cannot_pair_old_settings_with_a_new_key() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        let startup = load(&config).unwrap();
        let result = read_startup_keys(&config, &startup, |path| {
            let _lock = config_write_lock(&config)?;
            std::fs::write(
                &config,
                "version: 1\nproviders:\n  fixture:\n    one: {url: new}\n",
            )?;
            save_key(path, &id("one"), Some("new-key"))?;
            load_keys(path)
        });
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("changed during startup")
        );
    }

    #[test]
    fn startup_waits_for_the_first_key_after_the_config_rename() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        let lock = config_write_lock(&config).unwrap();
        std::fs::write(&config, "version: 1\n").unwrap();
        let startup = load(&config).unwrap();
        let (send, received) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| send.send(load_startup_keys(&config, &startup)).unwrap());
            assert!(matches!(
                received.recv_timeout(std::time::Duration::from_millis(100)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            save_key(
                &dir.path().join("credentials.json"),
                &id("first"),
                Some("key"),
            )
            .unwrap();
            drop(lock);
            let keys = received.recv().unwrap().unwrap();
            assert_eq!(keys.iter().next(), Some((&id("first"), "key")));
        });
    }

    #[test]
    fn concurrent_writers_lose_no_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        std::thread::scope(|scope| {
            for n in 0..8 {
                let path = &path;
                scope.spawn(move || save_key(path, &id(&format!("n{n}")), Some("key")).unwrap());
            }
        });
        assert_eq!(stored(&path).len(), 8);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_reported_without_its_content_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        for bad in [
            "sk-sentinel",
            r#"{"version": "sk-sentinel", "keys": {}}"#,
            r#"{"version": 2, "keys": {"fixture/one": "sk-sentinel"}}"#,
            r#"{"version": 1, "keys": {"unqualified": "sk-sentinel"}}"#,
        ] {
            std::fs::write(&path, bad).unwrap();
            let error = save_key(&path, &id("one"), Some("new")).unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains("credentials.json"), "{error}");
            assert!(!error.contains("sk-sentinel"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
    }
}
