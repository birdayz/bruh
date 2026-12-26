//! Sessions an earlier bruh left with work to continue (RFC 0035): a turn
//! running, a reply owed, or a background task open in the journal whose
//! completion notice is still owed.
//!
//! A crash, `SIGKILL` or closed terminal leaves the journal saying a turn is
//! running (or a task open), and its entry in the store's working index. A running daemon
//! adopts those; without one, the human has to know they exist. This finds
//! them so startup can say so. It never resumes anything itself.

use bruh_core::durable::Durable;
use bruh_core::session_store::SessionStore;
use std::path::{Path, PathBuf};

/// Journals the working index lists that still need work and whose lease is
/// free, so nobody is running them now. `skip` is a journal about to be
/// resumed anyway. Blocking: loads each candidate.
///
/// Stale entries (finished turns, journals with nothing owed and no open
/// background task whose notice is still owed) are dropped from the index
/// on the way. A journal held by another process, or one that cannot be
/// read, is left alone and not reported.
pub fn find(store: &dyn SessionStore, skip: Option<&Path>) -> Vec<PathBuf> {
    let Ok(candidates) = store.working() else {
        return Vec::new();
    };
    let skip = skip.and_then(|path| path.canonicalize().ok());
    let mut found = Vec::new();
    for path in candidates {
        // An agent's journal is continued with its root's; it is not a
        // session a person resumes.
        if is_agent_journal(&path) || skip.is_some() && path.canonicalize().ok() == skip {
            continue;
        }
        // The lease is the only honest answer to "is someone running it":
        // a live process holds it, a dead one cannot.
        let Ok((writer, loaded)) = store.open_and_load(&path) else {
            continue;
        };
        let needs_work = Durable::fold(&loaded.records).needs_work_at(&path);
        drop(writer);
        if needs_work {
            found.push(path);
        } else {
            // The store rechecks under its own lease. A turn that started
            // after this scan released the writer must keep its marker.
            let _ = store.forget_working(&path);
        }
    }
    found
}

/// `<sessions>/agents/<root>/<agent>.jsonl`: where a session's other agents
/// keep their journals.
fn is_agent_journal(path: &Path) -> bool {
    path.parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .is_some_and(|name| name == "agents")
}

/// The startup line naming them, or nothing when there are none.
pub fn notice(found: &[PathBuf]) -> Option<String> {
    let first = found.first()?;
    Some(match found.len() {
        1 => format!(
            "1 session was interrupted; bruh --resume {} continues it",
            first.display()
        ),
        n => format!(
            "{n} sessions were interrupted; bruh --resume {} continues one",
            first.display()
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notice_names_a_session_to_resume() {
        assert_eq!(notice(&[]), None);
        let one = vec![PathBuf::from("/s/a.jsonl")];
        assert_eq!(
            notice(&one).unwrap(),
            "1 session was interrupted; bruh --resume /s/a.jsonl continues it"
        );
        let two = vec![PathBuf::from("/s/a.jsonl"), PathBuf::from("/s/b.jsonl")];
        assert_eq!(
            notice(&two).unwrap(),
            "2 sessions were interrupted; bruh --resume /s/a.jsonl continues one"
        );
    }

    #[test]
    fn a_turn_started_during_stale_cleanup_is_reported_by_the_next_scan() {
        use bruh_core::durable::Fact;
        use bruh_core::session::{Loaded, Meta, SessionRecord, SessionWriter};
        use bruh_core::session_store::{SessionInfo, SessionPage, SessionQuery};
        use bruh_session_store::JsonlStore;

        struct Interleaved(JsonlStore);
        impl SessionStore for Interleaved {
            fn create(&self, path: &Path, meta: &Meta) -> anyhow::Result<Box<dyn SessionWriter>> {
                self.0.create(path, meta)
            }
            fn open(&self, path: &Path) -> anyhow::Result<Box<dyn SessionWriter>> {
                self.0.open(path)
            }
            fn load(&self, path: &Path) -> anyhow::Result<Loaded> {
                self.0.load(path)
            }
            fn list(&self, query: &SessionQuery) -> anyhow::Result<SessionPage> {
                self.0.list(query)
            }
            fn metadata(&self, path: &Path) -> anyhow::Result<SessionInfo> {
                self.0.metadata(path)
            }
            fn rename(
                &self,
                path: &Path,
                revision: u64,
                name: Option<&str>,
            ) -> anyhow::Result<SessionInfo> {
                self.0.rename(path, revision, name)
            }
            fn reconcile(&self) -> anyhow::Result<Vec<String>> {
                self.0.reconcile()
            }
            fn working(&self) -> anyhow::Result<Vec<PathBuf>> {
                self.0.working()
            }
            fn forget_working(&self, path: &Path) -> anyhow::Result<()> {
                // The scan released its lease. Let another writer start a turn
                // and disappear before the stale cleanup reaches the store.
                let mut writer = self.0.open(path)?;
                writer.set_working(true)?;
                writer.append_records(&[SessionRecord::Durable(Fact::TurnStarted)])?;
                drop(writer);
                self.0.forget_working(path)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Interleaved(JsonlStore::new(dir.path()).unwrap());
        let path = dir.path().join("sessions/stale.jsonl");
        let meta = Meta {
            provider: bruh_core::provider::ProviderId::default_instance("mock"),
            model: "mock-1".into(),
            cwd: dir.path().display().to_string(),
        };
        let mut writer = store.create(&path, &meta).unwrap();
        writer.set_working(true).unwrap();
        let path = writer.path().to_path_buf();
        drop(writer);
        assert!(find(&store, None).is_empty());
        assert!(Durable::fold(&store.load(&path).unwrap().records).working);
        assert_eq!(find(&store, None), [path]);
    }

    #[test]
    fn an_agents_journal_is_not_offered() {
        assert!(is_agent_journal(Path::new(
            "/h/sessions/agents/root/a.jsonl"
        )));
        assert!(!is_agent_journal(Path::new("/h/sessions/root.jsonl")));
    }
}
