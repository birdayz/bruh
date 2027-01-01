//! Checkpoints into the CLI's own persisted transcripts.
//!
//! A rebuilt history never reproduces the bytes the CLI sent before: the CLI
//! renders its context into different messages of an imported transcript. So
//! every rebuild is a full prompt-cache miss. Resuming the CLI's transcript at
//! a recorded response boundary replays exactly what it sent instead.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};
use bruh_core::item::{Item, Role};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Enough to resume across an automatic-name or other auxiliary branch.
const MAX_CHECKPOINTS: usize = 8;

pub(crate) type Fingerprint = [u8; 32];

/// Running digests of authoritative items, image payloads included:
/// `prints[n]` identifies exactly `items[..n]`.
pub(crate) fn fingerprints(items: &[Item]) -> Result<Vec<Fingerprint>> {
    let mut prints = Vec::with_capacity(items.len() + 1);
    prints.push([0; 32]);
    extend(&mut prints, items)?;
    Ok(prints)
}

pub(crate) fn extend(prints: &mut Vec<Fingerprint>, items: &[Item]) -> Result<()> {
    let mut current = prints.last().copied().unwrap_or([0; 32]);
    for item in items {
        let mut hash = Sha256::new();
        hash.update(current);
        field(&mut hash, &serde_json::to_vec(item)?);
        // The journal form omits images, but the model saw them.
        if let Item::ToolResult { images, .. } = item {
            for image in images {
                field(&mut hash, image.media_type.as_bytes());
                field(&mut hash, image.data.as_bytes());
            }
        }
        current = hash.finalize().into();
        prints.push(current);
    }
    Ok(())
}

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

/// A response boundary: the first `len` items end at native entry `at`, the
/// last entry of API message `message` in transcript `session`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Checkpoint {
    pub len: usize,
    pub print: Fingerprint,
    pub session: String,
    pub at: String,
    pub message: String,
    pub pending: HashSet<String>,
}

impl Checkpoint {
    /// Whether `items` continue this boundary with input a resumed CLI takes:
    /// the complete pending result batch, of any size, then user messages.
    pub fn accepts(&self, items: &[Item], prints: &[Fingerprint]) -> bool {
        if self.len >= items.len() || prints.get(self.len) != Some(&self.print) {
            return false;
        }
        let mut remaining = self.pending.clone();
        for item in &items[self.len..] {
            match item {
                Item::ToolResult { id, .. } if remaining.remove(id) => {}
                Item::Message {
                    role: Role::User, ..
                } if remaining.is_empty() => {}
                _ => return false,
            }
        }
        remaining.is_empty()
    }
}

/// One conversation's checkpoints, all prefixes of its latest history.
#[derive(Clone)]
pub(crate) struct Record {
    pub snapshot: Fingerprint,
    pub checkpoints: Vec<Checkpoint>,
    pub at: Instant,
}

impl Record {
    pub fn new(snapshot: Fingerprint) -> Self {
        Self {
            snapshot,
            checkpoints: Vec::new(),
            at: Instant::now(),
        }
    }

    /// The latest checkpoint `items` continue, under identical request controls.
    pub fn find(
        &self,
        snapshot: &Fingerprint,
        items: &[Item],
        prints: &[Fingerprint],
    ) -> Option<Checkpoint> {
        if &self.snapshot != snapshot {
            return None;
        }
        self.checkpoints
            .iter()
            .rev()
            .find(|checkpoint| checkpoint.accepts(items, prints))
            .cloned()
    }

    /// Keep the checkpoints `prints` (the new history) still extends and add
    /// its own. Returns sessions no checkpoint references any more.
    pub fn advance(
        &mut self,
        snapshot: Fingerprint,
        prints: &[Fingerprint],
        next: Option<Checkpoint>,
    ) -> HashSet<String> {
        let before = self.sessions();
        if self.snapshot != snapshot {
            self.checkpoints.clear();
            self.snapshot = snapshot;
        }
        self.checkpoints
            .retain(|checkpoint| prints.get(checkpoint.len) == Some(&checkpoint.print));
        if let Some(next) = next {
            self.checkpoints
                .retain(|checkpoint| checkpoint.len < next.len);
            self.checkpoints.push(next);
        }
        let excess = self.checkpoints.len().saturating_sub(MAX_CHECKPOINTS);
        self.checkpoints.drain(..excess);
        self.at = Instant::now();
        let after = self.sessions();
        before.difference(&after).cloned().collect()
    }

    pub fn sessions(&self) -> HashSet<String> {
        self.checkpoints
            .iter()
            .map(|checkpoint| checkpoint.session.clone())
            .collect()
    }
}

/// Where the CLI keeps transcripts: its configuration directory, resolved the
/// way the child resolves it.
pub(crate) fn config_dir(configured: Option<&Path>) -> Option<PathBuf> {
    let inherited = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    configured
        .map(Path::to_path_buf)
        .or_else(|| inherited("CLAUDE_CONFIG_DIR"))
        .or_else(|| inherited("HOME").map(|home| home.join(".claude")))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Fingerprint> {
    let mut print = [0; 32];
    if text.len() != 64 {
        return None;
    }
    for (byte, pair) in print.iter_mut().zip(text.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(print)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    v: u32,
    snapshot: String,
    checkpoints: Vec<StoredCheckpoint>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCheckpoint {
    len: usize,
    print: String,
    session: String,
    at: String,
    message: String,
    pending: Vec<String>,
}

/// Checkpoint records on disk, so a restarted bruh resumes the CLI's
/// transcripts too. Only digests and native IDs, never conversation content.
#[derive(Clone)]
pub(crate) struct Store {
    root: PathBuf,
    instance: String,
}

impl Store {
    pub fn new(root: PathBuf, config: Option<&Path>) -> Self {
        let instance = config.map(|path| path.to_string_lossy().into_owned());
        Self {
            root,
            instance: instance.unwrap_or_default(),
        }
    }

    fn path(&self, key: &str) -> PathBuf {
        let mut hash = Sha256::new();
        field(&mut hash, self.instance.as_bytes());
        field(&mut hash, key.as_bytes());
        self.root
            .join(format!("{}.json", hex(&hash.finalize()[..20])))
    }

    /// A missing, expired or malformed record is no record.
    pub fn load(&self, key: &str, ttl: Duration) -> Option<Record> {
        let path = self.path(key);
        let age = std::fs::metadata(&path)
            .ok()?
            .modified()
            .ok()?
            .elapsed()
            .ok()?;
        let record = (age < ttl)
            .then(|| std::fs::read(&path).ok())
            .flatten()
            .and_then(|bytes| parse(&bytes).ok());
        if record.is_none() {
            let _ = std::fs::remove_file(path);
        }
        record
    }

    pub fn save(&self, key: &str, record: &Record) -> Result<()> {
        if record.checkpoints.is_empty() {
            self.remove(key);
            return Ok(());
        }
        let stored = Stored {
            v: 1,
            snapshot: hex(&record.snapshot),
            checkpoints: record
                .checkpoints
                .iter()
                .map(|checkpoint| {
                    let mut pending: Vec<_> = checkpoint.pending.iter().cloned().collect();
                    pending.sort();
                    StoredCheckpoint {
                        len: checkpoint.len,
                        print: hex(&checkpoint.print),
                        session: checkpoint.session.clone(),
                        at: checkpoint.at.clone(),
                        message: checkpoint.message.clone(),
                        pending,
                    }
                })
                .collect(),
        };
        let mut file = tempfile::NamedTempFile::new_in(&self.root)
            .context("claude-code-sdk: create native record")?;
        file.write_all(&serde_json::to_vec(&stored)?)?;
        file.persist(self.path(key))
            .context("claude-code-sdk: write native record")?;
        Ok(())
    }

    pub fn remove(&self, key: &str) {
        let _ = std::fs::remove_file(self.path(key));
    }

    /// Delete records idle longer than `ttl`. Returns their sessions.
    pub fn sweep(&self, ttl: Duration) -> HashSet<String> {
        let mut sessions = HashSet::new();
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return sessions;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let expired = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_none_or(|age| age >= ttl);
            if expired {
                if let Ok(record) = std::fs::read(&path)
                    .map_err(anyhow::Error::from)
                    .and_then(|bytes| parse(&bytes))
                {
                    sessions.extend(record.sessions());
                }
                let _ = std::fs::remove_file(path);
            }
        }
        sessions
    }
}

fn parse(bytes: &[u8]) -> Result<Record> {
    let stored: Stored = serde_json::from_slice(bytes)?;
    ensure!(stored.v == 1, "unknown native record version");
    let snapshot = unhex(&stored.snapshot).context("invalid snapshot")?;
    let mut checkpoints = Vec::new();
    for checkpoint in stored.checkpoints {
        ensure!(
            is_session_id(&checkpoint.session)
                && is_session_id(&checkpoint.at)
                && !checkpoint.message.is_empty()
                && checkpoint.message.len() <= 256
                && checkpoint.pending.iter().all(|id| !id.is_empty())
                && checkpoints
                    .last()
                    .is_none_or(|last: &Checkpoint| last.len < checkpoint.len),
            "invalid native checkpoint"
        );
        checkpoints.push(Checkpoint {
            len: checkpoint.len,
            print: unhex(&checkpoint.print).context("invalid fingerprint")?,
            session: checkpoint.session,
            at: checkpoint.at,
            message: checkpoint.message,
            pending: checkpoint.pending.into_iter().collect(),
        });
    }
    ensure!(
        checkpoints.len() <= MAX_CHECKPOINTS,
        "too many native checkpoints"
    );
    Ok(Record {
        snapshot,
        checkpoints,
        at: Instant::now(),
    })
}

/// The CLI's project directory for a working directory, as it names short ones.
fn project_name(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Delete transcripts in the shared workspace's project that nothing touched
/// for `ttl`. Only bruh's actors use that working directory.
pub(crate) fn sweep_workspace(config: &Path, workspace: &Path, ttl: Duration) {
    let project = config.join("projects").join(project_name(workspace));
    let Ok(entries) = std::fs::read_dir(&project) else {
        return;
    };
    let mut stale = HashSet::new();
    for entry in entries.flatten() {
        // A transcript's side directory goes with it, by the transcript's age.
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(session) = name.strip_suffix(".jsonl") else {
            continue;
        };
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age >= ttl);
        if old && is_session_id(session) {
            stale.insert(session.to_owned());
        }
    }
    remove_sessions(config, &stale);
}

pub(crate) fn is_session_id(id: &str) -> bool {
    uuid::Uuid::try_parse(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
}

/// Delete transcripts bruh created and no longer references. Only ever paths
/// named by a session ID bruh generated, inside the CLI's project directories.
pub(crate) fn remove_sessions(config: &Path, sessions: &HashSet<String>) {
    let Ok(projects) = std::fs::read_dir(config.join("projects")) else {
        return;
    };
    for project in projects.flatten() {
        let project = project.path();
        if std::fs::symlink_metadata(&project).map_or(true, |meta| !meta.is_dir()) {
            continue;
        }
        for session in sessions.iter().filter(|id| is_session_id(id)) {
            let _ = std::fs::remove_file(project.join(format!("{session}.jsonl")));
            let side = project.join(session);
            if std::fs::symlink_metadata(&side).is_ok_and(|meta| meta.is_dir()) {
                let _ = std::fs::remove_dir_all(side);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Item {
        Item::user(text)
    }

    fn checkpoint(items: &[Item], pending: &[&str], session: &str) -> Checkpoint {
        Checkpoint {
            len: items.len(),
            print: *fingerprints(items).unwrap().last().unwrap(),
            session: session.into(),
            at: "at".into(),
            message: "message".into(),
            pending: pending.iter().map(|id| id.to_string()).collect(),
        }
    }

    fn call(id: &str) -> Item {
        Item::ToolCall {
            id: id.into(),
            name: "read".into(),
            args: "{}".into(),
            opaque: None,
        }
    }

    fn result(id: &str, images: usize) -> Item {
        Item::ToolResult {
            id: id.into(),
            output: "out".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            elapsed: None,
            is_error: false,
            presentation: None,
            synthetic: None,
            images: (0..images)
                .map(|n| bruh_core::item::Image {
                    media_type: "image/png".into(),
                    data: format!("data{n}"),
                })
                .collect(),
        }
    }

    #[test]
    fn fingerprints_cover_image_payloads_the_journal_omits() {
        let a = fingerprints(&[result("a", 1)]).unwrap();
        let b = fingerprints(&[result("a", 0)]).unwrap();
        assert_eq!(a[0], b[0]);
        assert_ne!(a[1], b[1]);
        let mut extended = fingerprints(&[user("one")]).unwrap();
        extend(&mut extended, &[user("two")]).unwrap();
        assert_eq!(extended, fingerprints(&[user("one"), user("two")]).unwrap());
    }

    #[test]
    fn checkpoints_accept_only_user_input_or_the_exact_result_batch() {
        let base = [user("start"), Item::assistant("answer")];
        let at_final = checkpoint(&base, &[], "s");
        let next = [base.to_vec(), vec![user("more"), user("again")]].concat();
        assert!(at_final.accepts(&next, &fingerprints(&next).unwrap()));
        assert!(!at_final.accepts(&base, &fingerprints(&base).unwrap()));
        let edited = [
            vec![user("other"), Item::assistant("answer")],
            vec![user("more")],
        ]
        .concat();
        assert!(!at_final.accepts(&edited, &fingerprints(&edited).unwrap()));
        let assistant = [base.to_vec(), vec![user("more"), Item::assistant("x")]].concat();
        assert!(!at_final.accepts(&assistant, &fingerprints(&assistant).unwrap()));

        let tools = [user("start"), call("a"), call("b")];
        let at_tools = checkpoint(&tools, &["a", "b"], "s");
        for (suffix, ok) in [
            (vec![result("b", 0), result("a", 2)], true),
            (vec![result("a", 0), result("b", 0), user("steer")], true),
            (vec![result("a", 0)], false),
            (vec![result("a", 0), user("steer"), result("b", 0)], false),
            (vec![user("steer")], false),
            (vec![result("a", 0), result("b", 0), result("a", 0)], false),
        ] {
            let items = [tools.to_vec(), suffix].concat();
            assert_eq!(at_tools.accepts(&items, &fingerprints(&items).unwrap()), ok);
        }
    }

    #[test]
    fn advancing_drops_branches_and_reports_unreferenced_sessions() {
        let snapshot = [1; 32];
        let h = [user("start"), Item::assistant("answer")];
        let branch = [h.to_vec(), vec![user("name it"), Item::assistant("{}")]].concat();
        let mut record = Record::new(snapshot);
        assert!(
            record
                .advance(
                    snapshot,
                    &fingerprints(&h).unwrap(),
                    Some(checkpoint(&h, &[], "s1"))
                )
                .is_empty()
        );
        record.advance(
            snapshot,
            &fingerprints(&branch).unwrap(),
            Some(checkpoint(&branch, &[], "s1")),
        );
        assert_eq!(record.checkpoints.len(), 2);
        // The real next turn branches off before the auxiliary exchange.
        let real = [h.to_vec(), vec![user("next")]].concat();
        let found = record
            .find(&snapshot, &real, &fingerprints(&real).unwrap())
            .unwrap();
        assert_eq!(found.len, 2);
        assert!(
            record
                .find(&[2; 32], &real, &fingerprints(&real).unwrap())
                .is_none()
        );
        let done = [real.to_vec(), vec![Item::assistant("ok")]].concat();
        let dropped = record.advance(
            snapshot,
            &fingerprints(&done).unwrap(),
            Some(checkpoint(&done, &[], "s2")),
        );
        assert!(dropped.is_empty(), "s1 still holds the shared prefix");
        assert_eq!(
            record.checkpoints.iter().map(|c| c.len).collect::<Vec<_>>(),
            [2, 4]
        );
        let dropped = record.advance([3; 32], &fingerprints(&done).unwrap(), None);
        assert_eq!(dropped, ["s1".to_string(), "s2".to_string()].into());
        assert!(record.checkpoints.is_empty());
    }

    #[test]
    fn checkpoint_count_is_bounded() {
        let snapshot = [1; 32];
        let mut record = Record::new(snapshot);
        let mut items = vec![user("start")];
        for n in 0..20 {
            items.push(Item::assistant(format!("answer {n}")));
            let prints = fingerprints(&items).unwrap();
            record.advance(
                snapshot,
                &prints,
                Some(checkpoint(&items, &[], &format!("s{n}"))),
            );
            items.push(user("more"));
        }
        assert_eq!(record.checkpoints.len(), MAX_CHECKPOINTS);
        assert_eq!(record.checkpoints.last().unwrap().session, "s19");
    }

    #[test]
    fn removal_only_touches_generated_session_names() {
        let config = tempfile::tempdir().unwrap();
        let project = config.path().join("projects").join("-workspace");
        std::fs::create_dir_all(&project).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let keep = uuid::Uuid::new_v4().to_string();
        for name in [
            format!("{id}.jsonl"),
            format!("{keep}.jsonl"),
            "x.jsonl".into(),
        ] {
            std::fs::write(project.join(name), "{}").unwrap();
        }
        std::fs::create_dir(project.join(&id)).unwrap();
        remove_sessions(
            config.path(),
            &[id.clone(), "../x".into(), "x".into()].into(),
        );
        assert!(!project.join(format!("{id}.jsonl")).exists());
        assert!(!project.join(&id).exists());
        assert!(project.join(format!("{keep}.jsonl")).exists());
        assert!(project.join("x.jsonl").exists());
        assert!(!is_session_id("3F2504E0-4F89-11D3-9A0C-0305E82C3301"));
    }

    fn age(path: &Path, by: Duration) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - by)
            .unwrap();
    }

    #[test]
    fn stored_records_round_trip_and_bad_or_expired_ones_are_discarded() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().into(), None);
        let other = Store::new(root.path().into(), Some(Path::new("/config")));
        let items = [user("start"), call("a")];
        let session = uuid::Uuid::new_v4().to_string();
        let mut record = Record::new([7; 32]);
        let mut checkpoint = checkpoint(&items, &["a"], &session);
        checkpoint.at = uuid::Uuid::new_v4().to_string();
        record.advance(
            [7; 32],
            &fingerprints(&items).unwrap(),
            Some(checkpoint.clone()),
        );
        store.save("key", &record).unwrap();
        let loaded = store.load("key", Duration::from_secs(60)).unwrap();
        assert_eq!(loaded.snapshot, [7; 32]);
        assert_eq!(loaded.checkpoints, [checkpoint]);
        assert!(
            other.load("key", Duration::from_secs(60)).is_none(),
            "instances are separate"
        );
        let text = std::fs::read_to_string(store.path("key")).unwrap();
        assert!(!text.contains("start"), "records hold digests, not content");

        age(&store.path("key"), Duration::from_secs(120));
        assert!(store.load("key", Duration::from_secs(60)).is_none());
        assert!(!store.path("key").exists());

        std::fs::write(store.path("bad"), "{\"v\":2}").unwrap();
        assert!(store.load("bad", Duration::from_secs(60)).is_none());
        assert!(!store.path("bad").exists());

        store.save("key", &record).unwrap();
        store.save("empty", &record).unwrap();
        store.save("empty", &Record::new([7; 32])).unwrap();
        assert!(!store.path("empty").exists());
        age(&store.path("key"), Duration::from_secs(120));
        assert_eq!(store.sweep(Duration::from_secs(60)), [session].into());
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }

    #[test]
    fn workspace_sweep_deletes_only_old_transcripts_with_their_side_directories() {
        let config = tempfile::tempdir().unwrap();
        let workspace = Path::new("/home/me/.bruh/claude-code-sdk/workspace");
        let project = config
            .path()
            .join("projects")
            .join("-home-me--bruh-claude-code-sdk-workspace");
        std::fs::create_dir_all(&project).unwrap();
        let old = uuid::Uuid::new_v4().to_string();
        let fresh = uuid::Uuid::new_v4().to_string();
        for id in [&old, &fresh] {
            std::fs::write(project.join(format!("{id}.jsonl")), "{}").unwrap();
            std::fs::create_dir(project.join(id)).unwrap();
        }
        age(
            &project.join(format!("{old}.jsonl")),
            Duration::from_secs(120),
        );
        sweep_workspace(config.path(), workspace, Duration::from_secs(60));
        assert!(!project.join(format!("{old}.jsonl")).exists());
        assert!(!project.join(&old).exists());
        assert!(project.join(format!("{fresh}.jsonl")).exists());
        assert!(project.join(&fresh).exists());
    }
}
