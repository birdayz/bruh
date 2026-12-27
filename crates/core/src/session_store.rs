//! Session catalog and journal boundary. Implementations live outside core.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result, ensure};

use crate::session::{Loaded, Meta, SessionRecord, SessionWriter};

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub path: PathBuf,
    pub name: Option<String>,
    pub meta: Meta,
    pub activity: i64,
    pub revision: u64,
}

/// Automatic-title eligibility and its durable claimed-attempt cursor.
/// A backend returns `None` when unsupported, unregistered, manually pinned, or
/// temporarily unavailable for best-effort metadata work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoNameState {
    pub name: Option<String>,
    pub revision: u64,
    pub attempted_through_human_turn: u64,
}

/// Resume with the same filters, or start a new traversal.
#[derive(Debug, Clone)]
pub struct SessionCursor {
    pub activity: i64,
    pub path: PathBuf,
    pub project: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SessionQuery {
    pub project: Option<String>,
    pub after: Option<SessionCursor>,
    pub limit: usize,
}

impl Default for SessionQuery {
    fn default() -> Self {
        Self {
            project: None,
            after: None,
            limit: 50,
        }
    }
}

#[derive(Debug)]
pub struct SessionPage {
    pub sessions: Vec<SessionInfo>,
    pub next: Option<SessionCursor>,
}

/// Blocking I/O. Frontends schedule catalog/replay work off their UI executor.
/// Paths are the local session identity; implementations must not expose SQL.
///
/// A writer holds its journal's lease exclusively: `create`, `open` and
/// `open_and_load` fail with [`InUse`](crate::session::InUse) in their error
/// chain while another writer holds it. `load` takes no lease.
pub trait SessionStore: Send + Sync {
    fn create(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>>;
    fn open(&self, path: &Path) -> Result<Box<dyn SessionWriter>>;
    fn load(&self, path: &Path) -> Result<Loaded>;
    /// `open` then `load`: continue a journal under the writer's lease. A
    /// backend that can replay while it opens should, and read the journal once.
    fn open_and_load(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Loaded)> {
        let writer = self.open(path)?;
        let loaded = self.load(path)?;
        Ok((writer, loaded))
    }
    fn list(&self, query: &SessionQuery) -> Result<SessionPage>;
    fn metadata(&self, path: &Path) -> Result<SessionInfo>;
    /// Automatic-title state, or `None` if unsupported, manually pinned, or busy.
    /// Best-effort admission must not wait behind background metadata work. This
    /// must not create a journal or make an absent session eligible.
    fn automatic_name_state(&self, _path: &Path) -> Result<Option<AutoNameState>> {
        Ok(None)
    }
    /// Claim one attempt by atomically checking automatic eligibility, the
    /// public name revision, and an older attempt cursor. Claims persist the
    /// new cursor without changing the public name revision. A lost race or
    /// duplicate attempt or busy storage returns `None`; callers must not
    /// read-and-retry it.
    fn claim_automatic_name(
        &self,
        _path: &Path,
        _expected_revision: u64,
        _through_human_turn: u64,
    ) -> Result<Option<AutoNameState>> {
        Ok(None)
    }
    /// Save only the exact still-automatic revision/cursor previously claimed.
    /// A manual rename, newer claim, stale result, or busy storage returns `None`.
    /// An unchanged name does not advance the public revision. No journal is created.
    fn save_automatic_name(
        &self,
        _path: &Path,
        _expected_revision: u64,
        _through_human_turn: u64,
        _name: &str,
    ) -> Result<Option<SessionInfo>> {
        Ok(None)
    }
    /// Backend-owned saved explicit effort, when recorded separately from the
    /// journal's provider/model header. Ordinary journals use the model default.
    /// This is blocking metadata I/O, with no provider lookup or journal mutation.
    fn saved_effort(&self, _path: &Path) -> Result<Option<String>> {
        Ok(None)
    }
    /// First logical record belonging to this session's own context measurement.
    /// Earlier usage remains historical accounting, not a measurement of this
    /// session. Ordinary journals own all their history and default to zero.
    fn context_measurement_start(&self, _path: &Path) -> Result<usize> {
        Ok(0)
    }
    fn rename(&self, path: &Path, revision: u64, name: Option<&str>) -> Result<SessionInfo>;
    /// Refresh any maintained catalog from its backing journals.
    /// Returns diagnostics for individual journals that could not be discovered.
    fn reconcile(&self) -> Result<Vec<String>>;
    /// The durable inbox of the journal at `path`, for a producer that does
    /// not hold its lease (RFC 0035).
    fn durable_inbox(
        &self,
        _path: &Path,
    ) -> Option<std::sync::Arc<dyn crate::session::DurableInbox>> {
        None
    }
    /// Journals the index says may need work: candidates for an executor to
    /// load, fold and drive. Stale entries are expected.
    fn working(&self) -> Result<Vec<std::path::PathBuf>> {
        Ok(Vec::new())
    }
    /// Drop `path` from the index if idle with an empty inbox. Implementations
    /// recheck under a lease excluding writers and leave busy journals alone.
    fn forget_working(&self, _path: &Path) -> Result<()> {
        Ok(())
    }
    /// The call log of the journal at `path`, for a reader that does not hold
    /// its lease; `None` when the backend keeps none.
    fn call_log(&self, _path: &Path) -> Option<Arc<dyn crate::call_log::CallLog>> {
        None
    }
}

pub fn validate_name(name: &str) -> Result<&str> {
    let name = name.trim();
    ensure!(!name.is_empty(), "session name cannot be empty");
    ensure!(
        name.chars().count() <= 256,
        "session name is longer than 256 characters"
    );
    ensure!(
        !name.chars().any(char::is_control),
        "session name cannot contain control characters"
    );
    Ok(name)
}

/// Start a new session with a lazily created journal. Launching and quitting,
/// or only browsing panels, saves nothing. Preparing the working marker
/// or naming the session can materialize its header before the first item.
///
/// Records that precede the first conversation item (plugin facts, say) are
/// held in memory and committed in the same group as that item, so the
/// journal reads exactly as if it had been created at startup.
///
/// The returned store wraps `store` and is the one frontends should use: until
/// the journal exists it reports the session as unnamed, and renaming it
/// creates the journal first, because naming a session is asking to keep it.
pub fn deferred(
    store: Arc<dyn SessionStore>,
    path: PathBuf,
    meta: Meta,
) -> (DeferredWriter, Arc<dyn SessionStore>) {
    // Report the identity the created journal will have: its directory
    // canonicalized, as writers report theirs.
    let path = match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => dir
            .canonicalize()
            .map_or_else(|_| path.clone(), |dir| dir.join(name)),
        _ => path,
    };
    let state = Arc::new(Mutex::new(Deferred {
        store: store.clone(),
        path: path.clone(),
        meta,
        pending: Vec::new(),
        mark_pending: false,
        inner: None,
    }));
    let view = DeferredStore {
        inner: store,
        path: path.clone(),
        state: Arc::downgrade(&state),
    };
    (DeferredWriter { path, state }, Arc::new(view))
}

struct Deferred {
    store: Arc<dyn SessionStore>,
    path: PathBuf,
    meta: Meta,
    pending: Vec<SessionRecord>,
    /// An outstanding premark, cleared only after the actual writer marks.
    mark_pending: bool,
    inner: Option<Box<dyn SessionWriter>>,
}

impl Deferred {
    /// Create the journal, committing `records` after anything held back as
    /// one group.
    fn create(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.inner = Some(self.store.create(&self.path, &self.meta)?);
        self.append_created(records)
    }

    fn apply_mark(&mut self) -> Result<()> {
        if self.mark_pending
            && let Some(inner) = &mut self.inner
        {
            inner
                .set_working(true)
                .context(crate::session::IndexMarkError)?;
            self.mark_pending = false;
        }
        Ok(())
    }

    fn append_created(&mut self, records: &[SessionRecord]) -> Result<()> {
        // A rename can create the header and fail to publish the cached mark.
        // That still leaves a live writer, but no batch may bypass the mark.
        self.apply_mark()?;
        let inner = self.inner.as_mut().expect("created writer");
        if self.pending.is_empty() {
            if records.is_empty() {
                Ok(())
            } else {
                inner.append_records(records)
            }
        } else {
            let mut group = std::mem::take(&mut self.pending);
            group.extend_from_slice(records);
            inner.append_records(&group)
        }
    }
}

/// The writer half of [`deferred`].
pub struct DeferredWriter {
    path: PathBuf,
    state: Arc<Mutex<Deferred>>,
}

impl DeferredWriter {
    /// Whether the journal exists yet.
    pub fn created(&self) -> bool {
        lock(&self.state).inner.is_some()
    }
}

impl SessionWriter for DeferredWriter {
    fn path(&self) -> &Path {
        &self.path
    }

    fn scratchpad(&self) -> Result<Option<PathBuf>> {
        lock(&self.state)
            .inner
            .as_ref()
            .map_or(Ok(None), |inner| inner.scratchpad())
    }

    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        let mut state = lock(&self.state);
        let result = if state.inner.is_some() {
            state.append_created(records)
        } else if records
            .iter()
            .any(|r| matches!(r, SessionRecord::Item(_) | SessionRecord::Compacted(_)))
        {
            state.create(records)
        } else {
            state.pending.extend_from_slice(records);
            Ok(())
        };
        if let Some(inner) = &state.inner {
            self.path = inner.path().to_path_buf();
        }
        result
    }

    fn sync(&mut self) -> Result<()> {
        lock(&self.state)
            .inner
            .as_mut()
            .map_or(Ok(()), |inner| inner.sync())
    }

    fn durable_inbox(&self) -> Option<Arc<dyn crate::session::DurableInbox>> {
        Some(Arc::new(DeferredInbox(Arc::downgrade(&self.state))))
    }

    fn set_working(&mut self, working: bool) -> Result<()> {
        let mut state = lock(&self.state);
        state.mark_pending = working;
        if working {
            state.apply_mark()
        } else {
            state
                .inner
                .as_mut()
                .map_or(Ok(()), |inner| inner.set_working(false))
        }
    }

    fn prepare_working(&mut self) -> Result<()> {
        let mut state = lock(&self.state);
        if state.inner.is_none() {
            state.inner = Some(state.store.create(&state.path, &state.meta)?);
        }
        self.path = state
            .inner
            .as_ref()
            .expect("created writer")
            .path()
            .to_path_buf();
        state.mark_pending = true;
        state.apply_mark()
    }

    /// The created journal's log, looked up as calls arrive: an agent asks
    /// once, when the journal may not exist yet.
    fn call_log(&self) -> Option<Arc<dyn crate::call_log::CallLog>> {
        Some(Arc::new(DeferredCallLog(Arc::downgrade(&self.state))))
    }
}

/// A live handle resolves the real inbox without reacquiring the agent's
/// queue lock when the lazy writer materializes during a commit.
struct DeferredInbox(Weak<Mutex<Deferred>>);

impl DeferredInbox {
    fn inner(&self) -> Option<Arc<dyn crate::session::DurableInbox>> {
        let state = self.0.upgrade()?;
        let state = lock(&state);
        state.inner.as_ref()?.durable_inbox()
    }
}

impl crate::session::DurableInbox for DeferredInbox {
    fn available(&self) -> bool {
        self.inner().is_some_and(|inbox| inbox.available())
    }

    fn put(&self, input: &crate::session::StoredInput) -> Result<()> {
        self.inner().context("the deferred journal has no durable inbox yet")?.put(input)
    }

    fn remove(&self, ids: &[String]) -> Result<()> {
        if let Some(inbox) = self.inner() { inbox.remove(ids)?; }
        Ok(())
    }

    fn cancel_prepared(&self, id: &str) -> Result<()> {
        let state = self.0.upgrade()
            .context("cannot verify prepared inbox cleanup after deferred writer retirement")?;
        let backing = {
            let state = lock(&state);
            let Some(inner) = &state.inner else { return Ok(()) };
            inner.durable_inbox().context("cannot verify prepared inbox cleanup without a backing inbox")?
        };
        backing.cancel_prepared(id)
    }

    fn list(&self) -> Result<Vec<crate::session::StoredInput>> {
        self.inner().map_or_else(|| Ok(Vec::new()), |inbox| inbox.list())
    }
}

/// [`DeferredWriter`]'s call log: the created journal's, nothing before.
struct DeferredCallLog(Weak<Mutex<Deferred>>);

impl DeferredCallLog {
    fn inner(&self) -> Option<Arc<dyn crate::call_log::CallLog>> {
        let state = self.0.upgrade()?;
        let state = lock(&state);
        state.inner.as_ref()?.call_log()
    }
}

impl crate::call_log::CallLog for DeferredCallLog {
    fn begin(&self, execution: &str) -> Result<()> {
        match self.inner() {
            Some(log) => log.begin(execution),
            None => Ok(()),
        }
    }
    fn append(&self, calls: &[crate::call_log::LoggedCall]) -> Result<()> {
        match self.inner() {
            Some(log) => log.append(calls),
            None => Ok(()),
        }
    }
    fn page(
        &self,
        execution: &str,
        filter: Option<&crate::call_log::CallFilter>,
        offset: usize,
        limit: usize,
    ) -> Result<Option<crate::call_log::CallPage>> {
        match self.inner() {
            Some(log) => log.page(execution, filter, offset, limit),
            None => Ok(None),
        }
    }
}

/// The store half of [`deferred`]: `inner`, except for the one session that
/// does not exist yet.
struct DeferredStore {
    inner: Arc<dyn SessionStore>,
    path: PathBuf,
    /// Weak: once the agent drops the writer, nothing is left to create.
    state: Weak<Mutex<Deferred>>,
}

impl DeferredStore {
    /// The deferred session's state, while `path` names it and it is uncreated.
    fn uncreated(&self, path: &Path) -> Option<Arc<Mutex<Deferred>>> {
        if path != self.path {
            return None;
        }
        let state = self.state.upgrade()?;
        let uncreated = lock(&state).inner.is_none();
        uncreated.then_some(state)
    }
}

impl SessionStore for DeferredStore {
    fn create(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.inner.create(path, meta)
    }
    fn open(&self, path: &Path) -> Result<Box<dyn SessionWriter>> {
        self.inner.open(path)
    }
    fn load(&self, path: &Path) -> Result<Loaded> {
        self.inner.load(path)
    }
    fn open_and_load(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Loaded)> {
        self.inner.open_and_load(path)
    }
    fn list(&self, query: &SessionQuery) -> Result<SessionPage> {
        self.inner.list(query)
    }
    fn automatic_name_state(&self, path: &Path) -> Result<Option<AutoNameState>> {
        self.inner.automatic_name_state(path)
    }
    fn claim_automatic_name(
        &self,
        path: &Path,
        expected_revision: u64,
        through_human_turn: u64,
    ) -> Result<Option<AutoNameState>> {
        self.inner
            .claim_automatic_name(path, expected_revision, through_human_turn)
    }
    fn save_automatic_name(
        &self,
        path: &Path,
        expected_revision: u64,
        through_human_turn: u64,
        name: &str,
    ) -> Result<Option<SessionInfo>> {
        self.inner
            .save_automatic_name(path, expected_revision, through_human_turn, name)
    }
    fn saved_effort(&self, path: &Path) -> Result<Option<String>> {
        self.inner.saved_effort(path)
    }
    fn context_measurement_start(&self, path: &Path) -> Result<usize> {
        self.inner.context_measurement_start(path)
    }
    fn metadata(&self, path: &Path) -> Result<SessionInfo> {
        match self.uncreated(path) {
            Some(state) => Ok(SessionInfo {
                path: path.to_path_buf(),
                name: None,
                meta: lock(&state).meta.clone(),
                activity: 0,
                revision: 0,
            }),
            None => self.inner.metadata(path),
        }
    }
    fn rename(&self, path: &Path, revision: u64, name: Option<&str>) -> Result<SessionInfo> {
        let Some(state) = self.uncreated(path) else {
            return self.inner.rename(path, revision, name);
        };
        {
            let mut state = lock(&state);
            // Checked again under the lock: the agent may have created it
            // since, and then the caller's revision is the one to honour.
            if state.inner.is_some() {
                drop(state);
                return self.inner.rename(path, revision, name);
            }
            state.create(&[])?;
        }
        // Nobody can have renamed a session that did not exist, so the
        // revision to check against is the created one's.
        let revision = self.inner.metadata(path)?.revision;
        self.inner.rename(path, revision, name)
    }
    fn reconcile(&self) -> Result<Vec<String>> {
        self.inner.reconcile()
    }
    fn durable_inbox(&self, path: &Path) -> Option<Arc<dyn crate::session::DurableInbox>> {
        self.inner.durable_inbox(path)
    }
    fn working(&self) -> Result<Vec<PathBuf>> {
        self.inner.working()
    }
    fn forget_working(&self, path: &Path) -> Result<()> {
        self.inner.forget_working(path)
    }
    fn call_log(&self, path: &Path) -> Option<Arc<dyn crate::call_log::CallLog>> {
        self.inner.call_log(path)
    }
}

fn lock(state: &Mutex<Deferred>) -> std::sync::MutexGuard<'_, Deferred> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::{Item, Usage};
    use std::collections::HashMap;

    /// A journal's record groups, its name, and its revision.
    type Journal = (Vec<Vec<SessionRecord>>, Option<String>, u64);

    #[derive(Default)]
    struct Memory(
        Mutex<HashMap<PathBuf, Journal>>,
        Mutex<[usize; 3]>,
        /// Every `set_working` that reached a created journal.
        Mutex<Vec<bool>>,
        /// The number of committed groups at each attempted mark.
        Mutex<Vec<usize>>,
        std::sync::atomic::AtomicBool,
        Mutex<Option<Arc<dyn crate::session::DurableInbox>>>,
        /// The materialized writer has no durable inbox.
        std::sync::atomic::AtomicBool,
    );

    struct EmptyInbox;

    impl crate::session::DurableInbox for EmptyInbox {
        fn put(&self, _: &crate::session::StoredInput) -> Result<()> {
            Ok(())
        }
        fn remove(&self, _: &[String]) -> Result<()> {
            Ok(())
        }
        fn list(&self) -> Result<Vec<crate::session::StoredInput>> {
            Ok(Vec::new())
        }
    }

    struct Writer(Arc<Memory>, PathBuf);

    impl SessionWriter for Writer {
        fn path(&self) -> &Path {
            &self.1
        }
        fn scratchpad(&self) -> Result<Option<PathBuf>> {
            ensure!(
                self.0.0.lock().unwrap().contains_key(&self.1),
                "journal must exist"
            );
            Ok(Some(self.1.with_extension("scratch")))
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            let mut journals = self.0.0.lock().unwrap();
            journals.get_mut(&self.1).unwrap().0.push(records.to_vec());
            Ok(())
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
        fn durable_inbox(&self) -> Option<Arc<dyn crate::session::DurableInbox>> {
            if self.0.6.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            Some(self.0.5.lock().unwrap().clone().unwrap_or_else(|| Arc::new(EmptyInbox)))
        }
        fn set_working(&mut self, working: bool) -> Result<()> {
            let groups = self.0.0.lock().unwrap()[&self.1].0.len();
            self.0.3.lock().unwrap().push(groups);
            ensure!(
                !self.0.4.load(std::sync::atomic::Ordering::Relaxed),
                "marker write failed"
            );
            self.0.2.lock().unwrap().push(working);
            Ok(())
        }
    }

    struct Store(Arc<Memory>);

    impl SessionStore for Store {
        fn automatic_name_state(&self, _: &Path) -> Result<Option<AutoNameState>> {
            self.0.1.lock().unwrap()[0] += 1;
            Ok(None)
        }
        fn claim_automatic_name(&self, _: &Path, _: u64, _: u64) -> Result<Option<AutoNameState>> {
            self.0.1.lock().unwrap()[1] += 1;
            Ok(None)
        }
        fn save_automatic_name(
            &self,
            _: &Path,
            _: u64,
            _: u64,
            _: &str,
        ) -> Result<Option<SessionInfo>> {
            self.0.1.lock().unwrap()[2] += 1;
            Ok(None)
        }
        fn create(&self, path: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
            let mut journals = self.0.0.lock().unwrap();
            ensure!(!journals.contains_key(path), "exists");
            // A created journal starts at a revision a caller cannot guess.
            journals.insert(path.into(), (Vec::new(), None, 7));
            Ok(Box::new(Writer(self.0.clone(), path.into())))
        }
        fn open(&self, _: &Path) -> Result<Box<dyn SessionWriter>> {
            unimplemented!()
        }
        fn load(&self, _: &Path) -> Result<Loaded> {
            unimplemented!()
        }
        fn list(&self, _: &SessionQuery) -> Result<SessionPage> {
            unimplemented!()
        }
        fn metadata(&self, path: &Path) -> Result<SessionInfo> {
            let journals = self.0.0.lock().unwrap();
            let (_, name, revision) = journals
                .get(path)
                .ok_or_else(|| anyhow::anyhow!("missing"))?;
            Ok(SessionInfo {
                path: path.into(),
                name: name.clone(),
                meta: meta(),
                activity: 0,
                revision: *revision,
            })
        }
        fn rename(&self, path: &Path, revision: u64, name: Option<&str>) -> Result<SessionInfo> {
            {
                let mut journals = self.0.0.lock().unwrap();
                let entry = journals
                    .get_mut(path)
                    .ok_or_else(|| anyhow::anyhow!("missing"))?;
                ensure!(entry.2 == revision, "stale revision");
                entry.1 = name.map(String::from);
                entry.2 += 1;
            }
            self.metadata(path)
        }
        fn reconcile(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    fn meta() -> Meta {
        Meta {
            provider: crate::provider::ProviderId::default_instance("mock"),
            model: "mock-1".into(),
            cwd: "/".into(),
        }
    }

    fn setup() -> (Arc<Memory>, DeferredWriter, Arc<dyn SessionStore>, PathBuf) {
        let memory = Arc::new(Memory::default());
        // No such directory, so the path is used exactly as given.
        let path = PathBuf::from("/nonexistent-bruh-test/new.jsonl");
        let (writer, store) = deferred(Arc::new(Store(memory.clone())), path.clone(), meta());
        (memory, writer, store, path)
    }

    fn usage() -> SessionRecord {
        SessionRecord::Usage(Usage::default().into())
    }

    #[test]
    fn nothing_is_created_until_conversation_and_earlier_records_join_its_group() {
        let (memory, mut writer, _, path) = setup();
        writer.append_records(&[usage()]).unwrap();
        writer.sync().unwrap();
        assert!(!writer.created());
        assert!(writer.scratchpad().unwrap().is_none());
        assert!(memory.0.lock().unwrap().is_empty());

        writer.append(&Item::user("hi")).unwrap();
        writer.append(&Item::assistant("hello")).unwrap();
        assert!(writer.created());
        assert_eq!(
            writer.scratchpad().unwrap(),
            Some(path.with_extension("scratch"))
        );
        let journals = memory.0.lock().unwrap();
        let groups = &journals[&path].0;
        assert_eq!(groups.len(), 2, "held records share the first item's group");
        assert!(matches!(
            groups[0].as_slice(),
            [SessionRecord::Usage(_), SessionRecord::Item(_)]
        ));
    }

    #[test]
    fn prepared_cleanup_cannot_succeed_after_a_deferred_writer_retires_during_put() {
        use crate::session::{DurableInbox, StoredInput, StoredInputKind};
        struct GatedInbox {
            saved: Mutex<Vec<StoredInput>>,
            entered: std::sync::mpsc::Sender<()>,
            release: Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl DurableInbox for GatedInbox {
            fn put(&self, input: &StoredInput) -> Result<()> {
                self.entered.send(())?;
                self.release.lock().unwrap().recv_timeout(std::time::Duration::from_secs(5))?;
                self.saved.lock().unwrap().push(input.clone());
                Ok(())
            }
            fn remove(&self, ids: &[String]) -> Result<()> {
                self.saved.lock().unwrap().retain(|input| !ids.contains(&input.id));
                Ok(())
            }
            fn list(&self) -> Result<Vec<StoredInput>> { Ok(self.saved.lock().unwrap().clone()) }
        }
        let (memory, mut writer, _, _) = setup();
        let (entered, waiting) = std::sync::mpsc::channel();
        let (release, receiving) = std::sync::mpsc::channel();
        let backing = Arc::new(GatedInbox { saved: Mutex::default(), entered, release: Mutex::new(receiving) });
        *memory.5.lock().unwrap() = Some(backing.clone());
        writer.prepare_working().unwrap();
        let handle = writer.durable_inbox().unwrap();
        let sending = std::thread::spawn({
            let handle = handle.clone();
            move || handle.put(&StoredInput {
                id: "send".into(), seq: 1, input: StoredInputKind::User { text: "prepared".into() },
            })
        });
        waiting.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        drop(writer);
        release.send(()).unwrap();
        sending.join().unwrap().unwrap();
        assert!(handle.cancel_prepared("send").is_err());
        assert_eq!(backing.list().unwrap().len(), 1);
    }

    #[test]
    fn durable_hooks_wait_for_the_journal_and_then_forward() {
        let (memory, mut writer, _, _) = setup();
        let inbox = writer.durable_inbox().unwrap();
        assert!(inbox.list().unwrap().is_empty());
        // Remembered, not lost: the journal does not exist yet.
        writer.set_working(true).unwrap();
        assert!(memory.2.lock().unwrap().is_empty());
        writer.append(&Item::user("hi")).unwrap();
        assert!(writer.durable_inbox().is_some());
        assert_eq!(*memory.2.lock().unwrap(), [true]);
        writer.set_working(false).unwrap();
        assert_eq!(*memory.2.lock().unwrap(), [true, false]);

        // Cleared before creation, nothing is applied at creation.
        let (memory, mut writer, _, _) = setup();
        writer.set_working(true).unwrap();
        writer.set_working(false).unwrap();
        writer.append(&Item::user("hi")).unwrap();
        assert!(memory.2.lock().unwrap().is_empty());
    }

    #[test]
    fn a_deferred_inbox_has_no_durable_target_until_a_backing_inbox_exists() {
        for no_backing in [false, true] {
            let (memory, mut writer, _, path) = setup();
            memory.6.store(no_backing, std::sync::atomic::Ordering::Relaxed);
            let inbox = crate::Inbox::new();
            inbox.set_session_path(Some(path.clone()));
            inbox.set_durable_inbox(writer.durable_inbox());
            assert_eq!(inbox.durable_journal_path(), None);
            assert!(!writer.created(), "probing the inbox must not create the journal");
            writer.append(&Item::user("hi")).unwrap();
            assert!(writer.created());
            assert_eq!(inbox.durable_journal_path(), (!no_backing).then_some(path));
            drop(writer);
            assert_eq!(inbox.durable_journal_path(), None);
        }
    }

    #[test]
    fn deferred_marker_precedes_the_first_commit_even_when_it_fails() {
        use crate::durable::Fact;
        for fail in [false, true] {
            let (memory, mut writer, _, path) = setup();
            memory.4.store(fail, std::sync::atomic::Ordering::Relaxed);
            writer.set_working(true).unwrap();
            assert!(!writer.created());
            let append = writer.append_records(&[
                SessionRecord::Durable(Fact::TurnStarted),
                SessionRecord::Item(Item::user("hello")),
            ]);
            assert_eq!(append.is_err(), fail);
            assert_eq!(*memory.3.lock().unwrap(), [0], "marked before append");
            assert_eq!(memory.0.lock().unwrap()[&path].0.len(), usize::from(!fail));
        }
    }

    #[test]
    fn preparing_a_deferred_marker_does_not_append_buffered_records() {
        let (memory, mut writer, _, path) = setup();
        let order = std::sync::atomic::Ordering::Relaxed;
        writer.append_records(&[usage()]).unwrap();
        memory.4.store(true, order);
        assert!(
            writer
                .prepare_working()
                .unwrap_err()
                .is::<crate::session::IndexMarkError>()
        );
        assert!(writer.created());
        assert!(memory.0.lock().unwrap()[&path].0.is_empty());
        memory.4.store(false, order);
        writer.prepare_working().unwrap();
        assert!(memory.0.lock().unwrap()[&path].0.is_empty());
        writer.append(&Item::user("hello")).unwrap();
        let journals = memory.0.lock().unwrap();
        assert!(matches!(
            journals[&path].0[0].as_slice(),
            [SessionRecord::Usage(_), SessionRecord::Item(_)]
        ));
    }

    #[test]
    fn a_failed_rename_time_mark_is_retried_before_append() {
        let (memory, mut writer, store, path) = setup();
        let order = std::sync::atomic::Ordering::Relaxed;
        memory.4.store(true, order);
        writer.append_records(&[usage()]).unwrap();
        writer.set_working(true).unwrap();
        assert!(store.rename(&path, 0, Some("named")).is_err());
        assert!(writer.created());
        assert!(writer.append(&Item::user("hello")).is_err());
        assert!(memory.0.lock().unwrap()[&path].0.is_empty());
        memory.4.store(false, order);
        writer.append(&Item::user("hello")).unwrap();
        assert_eq!(*memory.3.lock().unwrap(), [0, 0, 0]);
        let journals = memory.0.lock().unwrap();
        let groups = &journals[&path].0;
        assert_eq!(groups.len(), 1);
        assert!(matches!(
            groups[0].as_slice(),
            [SessionRecord::Usage(_), SessionRecord::Item(_)]
        ));
    }

    #[test]
    fn automatic_name_hooks_only_forward_and_never_create_a_deferred_journal() {
        let (memory, mut writer, store, path) = setup();
        writer.append_records(&[usage()]).unwrap();
        assert!(store.automatic_name_state(&path).unwrap().is_none());
        assert!(store.claim_automatic_name(&path, 0, 1).unwrap().is_none());
        assert!(
            store
                .save_automatic_name(&path, 0, 1, "not persisted")
                .unwrap()
                .is_none()
        );
        assert_eq!(*memory.1.lock().unwrap(), [1, 1, 1]);
        assert!(!writer.created());
        assert!(memory.0.lock().unwrap().is_empty());
    }

    #[test]
    fn an_uncreated_session_reads_as_unnamed_and_naming_it_creates_it() {
        let (memory, mut writer, store, path) = setup();
        writer.append_records(&[usage()]).unwrap();

        let info = store.metadata(&path).unwrap();
        assert_eq!((info.name, info.revision), (None, 0));
        assert!(
            memory.0.lock().unwrap().is_empty(),
            "reading creates nothing"
        );

        let named = store.rename(&path, info.revision, Some("kept")).unwrap();
        assert_eq!(named.name.as_deref(), Some("kept"));
        assert!(writer.created());
        {
            let journals = memory.0.lock().unwrap();
            assert_eq!(journals[&path].0.len(), 1, "held records are committed");
        }

        // From here on the writer appends to the journal the rename created.
        writer.append(&Item::user("hi")).unwrap();
        assert_eq!(memory.0.lock().unwrap()[&path].0.len(), 2);
        // And the store is the real one again, revision checks included.
        assert!(store.rename(&path, 0, None).is_err());
    }

    #[test]
    fn opening_and_loading_together_reaches_the_backend_as_one_request() {
        struct Combined;
        impl SessionStore for Combined {
            fn create(&self, _: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
                unimplemented!()
            }
            // Reading the journal twice would be the slow way to the same answer.
            fn open(&self, _: &Path) -> Result<Box<dyn SessionWriter>> {
                unimplemented!("open and load separately")
            }
            fn load(&self, _: &Path) -> Result<Loaded> {
                unimplemented!("open and load separately")
            }
            fn open_and_load(&self, _: &Path) -> Result<(Box<dyn SessionWriter>, Loaded)> {
                anyhow::bail!("together")
            }
            fn list(&self, _: &SessionQuery) -> Result<SessionPage> {
                unimplemented!()
            }
            fn metadata(&self, _: &Path) -> Result<SessionInfo> {
                unimplemented!()
            }
            fn rename(&self, _: &Path, _: u64, _: Option<&str>) -> Result<SessionInfo> {
                unimplemented!()
            }
            fn reconcile(&self) -> Result<Vec<String>> {
                unimplemented!()
            }
        }
        let (_writer, store) = deferred(Arc::new(Combined), "/new.jsonl".into(), meta());
        let error = store
            .open_and_load(Path::new("/other.jsonl"))
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "together");
    }

    #[test]
    fn other_sessions_and_a_dropped_writer_pass_straight_through() {
        let (memory, writer, store, path) = setup();
        assert!(store.metadata(Path::new("/elsewhere.jsonl")).is_err());
        drop(writer);
        assert!(store.metadata(&path).is_err());
        assert!(store.rename(&path, 0, Some("late")).is_err());
        assert!(memory.0.lock().unwrap().is_empty());
    }
}
