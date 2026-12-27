//! Explicit deletion includes preserved agents that could not be reopened.
use super::instances::{NamedInstances, named_instances};
use super::*;
use bruh_core::provider::Providers;
use bruh_session_store::open_unlisted;
use std::collections::HashMap;

fn setup() -> (Session, Providers) {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let providers = named_instances();
    let agents = make_agents(providers.clone());
    let root = Agent::new(
        providers
            .get(&ProviderId::new("mock", "alpha"))
            .unwrap()
            .clone(),
        Registry::new(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    );
    agents.attach_root(root.inbox(), Some(&journal));
    (
        Session {
            agents,
            root,
            _dir: dir,
            journal,
        },
        providers,
    )
}

fn make_agents(providers: Providers) -> Agents {
    Agents::new(
        Arc::new(NamedInstances { providers }),
        Registry::new(),
        vec![],
        Limits {
            depth: 3,
            ..Limits::default()
        },
    )
}

fn available_only(providers: &Providers) -> Providers {
    let mut available = Providers::new();
    available.register(
        providers
            .get(&ProviderId::new("mock", "alpha"))
            .unwrap()
            .clone(),
    );
    available
}

fn attach(s: &Session, providers: Providers) -> Agents {
    let agents = make_agents(providers);
    agents.attach_root(s.root.inbox(), Some(&s.journal));
    agents
}

async fn create(agents: &Agents, parent: &str, name: &str, instance: &str) {
    let mut request = create_request(name);
    request.provider = Some(ProviderId::new("mock", instance));
    request.model = Some("shared".into());
    request.effort = Some("high".into());
    agents.create(parent, request).await.unwrap();
}

fn manifest(s: &Session) -> Vec<Spec> {
    read_manifest(&agents_dir(&s.journal)).unwrap()
}

fn names(agents: &Agents) -> Vec<String> {
    let mut names: Vec<_> = agents
        .entries()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    names.sort();
    names
}

/// Builds agents on `beta` only while its computer is up.
struct Flaky {
    inner: NamedInstances,
    down: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl Factory for Flaky {
    async fn build(&self, build: Build) -> Result<Agent> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst)
            && build.spec.provider == ProviderId::new("mock", "beta")
        {
            bail!("computer beta-box is unavailable");
        }
        self.inner.build(build).await
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.inner.create_journal(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.inner.open_journal(path)
    }
}

#[tokio::test]
async fn an_agent_that_could_not_reopen_is_visible_and_a_message_reopens_it_once_it_can() {
    let (s, providers) = setup();
    create(&s.agents, ROOT, "missing", "beta").await;
    s.agents.shutdown(bruh_core::process::GRACE).await;

    let factory = Arc::new(Flaky {
        inner: NamedInstances {
            providers: providers.clone(),
        },
        down: std::sync::atomic::AtomicBool::new(true),
    });
    let agents = Agents::new(
        factory.clone(),
        Registry::new(),
        vec![],
        Limits {
            depth: 3,
            ..Limits::default()
        },
    );
    agents.attach_root(s.root.inbox(), Some(&s.journal));
    let (restored, failed) = agents.restore().await;
    assert!(restored.is_empty());
    assert_eq!(failed.len(), 1, "{failed:?}");

    let listed = crate::tool::list(&agents, ROOT);
    assert!(listed.contains("missing — not reopened"), "{listed}");
    assert!(listed.contains("beta-box is unavailable"), "{listed}");
    for error in [
        agents
            .create(ROOT, create_request("missing"))
            .await
            .unwrap_err()
            .to_string(),
        agents
            .send(ROOT, "missing", "hello")
            .err()
            .unwrap()
            .to_string(),
        agents.revive("missing").await.unwrap_err().to_string(),
    ] {
        assert!(error.contains("could not be reopened"), "{error}");
        assert!(error.contains("beta-box is unavailable"), "{error}");
    }
    agents.stop(Some(ROOT), "missing").unwrap();
    assert!(agents.entry("missing").is_none());

    factory
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    use bruh_core::tool::Tool as _;
    let tool = crate::AgentsTool::new(agents.clone(), ROOT, None);
    let out = tool
        .run(
            serde_json::json!({"action": "send", "to": "missing", "message": "hello"}),
            &ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
        .await;
    let bruh_core::tool::ToolOut::Done(done) = out else {
        panic!("send is never deferred");
    };
    let text = done.text;
    assert!(text.contains("queued for missing"), "{text}");
    assert!(agents.unopened().is_empty());
    assert!(agents.building().is_empty());
    let entry = agents.entry("missing").unwrap();
    assert_eq!(entry.provider, ProviderId::new("mock", "beta"));
    assert!(!crate::tool::list(&agents, ROOT).contains("not reopened"));
    agents.shutdown(bruh_core::process::GRACE).await;
}

#[tokio::test]
async fn unavailable_top_level_agent_can_be_deleted_by_root_and_its_name_reused() {
    let (s, providers) = setup();
    create(&s.agents, ROOT, "missing", "beta").await;
    create(&s.agents, ROOT, "sibling", "alpha").await;
    s.agents.shutdown(bruh_core::process::GRACE).await;

    let agents = attach(&s, available_only(&providers));
    let (restored, failed) = agents.restore().await;
    assert_eq!(restored, ["sibling"]);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].contains("missing"), "{failed:?}");
    let before = std::fs::read(agents_dir(&s.journal).join("agents.json")).unwrap();
    let error = agents.caller("sibling").delete("missing").unwrap_err();
    assert!(error.to_string().contains("ancestors"), "{error:#}");
    assert!(agents.caller("missing").delete("sibling").is_err());
    assert_eq!(
        std::fs::read(agents_dir(&s.journal).join("agents.json")).unwrap(),
        before
    );

    assert_eq!(agents.caller(ROOT).delete("missing").unwrap(), ["missing"]);
    assert_eq!(names(&agents), ["sibling"]);
    assert_eq!(
        agents
            .deleted()
            .iter()
            .map(|spec| spec.name.as_str())
            .collect::<Vec<_>>(),
        ["missing"]
    );
    let saved = manifest(&s)
        .into_iter()
        .find(|spec| spec.name == "missing")
        .unwrap();
    assert!(saved.deleted);
    assert_eq!(saved.provider, ProviderId::new("mock", "beta"));
    assert_eq!(saved.model, "shared");
    assert_eq!(saved.effort.as_deref(), Some("high"));
    assert!(agents.caller(ROOT).delete("missing").is_err());
    agents.shutdown(bruh_core::process::GRACE).await;

    let reopened = attach(&s, available_only(&providers));
    let (restored, failed) = reopened.restore().await;
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(restored, ["sibling"]);
    assert!(
        manifest(&s)
            .iter()
            .find(|spec| spec.name == "missing")
            .unwrap()
            .deleted
    );
    let replacement = reopened
        .create(ROOT, create_request("missing"))
        .await
        .unwrap();
    assert_eq!(replacement.provider, ProviderId::new("mock", "alpha"));
    assert_eq!(names(&reopened), ["missing", "sibling"]);
    reopened.shutdown(bruh_core::process::GRACE).await;
}

#[tokio::test]
async fn deletion_covers_mixed_live_and_unopened_subtrees_with_live_ancestor_authority() {
    for target in ["parent", "missing"] {
        let (s, providers) = setup();
        create(&s.agents, ROOT, "parent", "alpha").await;
        create(&s.agents, "parent", "missing", "beta").await;
        create(&s.agents, "missing", "grandchild", "alpha").await;
        create(&s.agents, "parent", "available", "alpha").await;
        create(&s.agents, ROOT, "outsider", "alpha").await;
        s.agents.shutdown(bruh_core::process::GRACE).await;

        let agents = attach(&s, available_only(&providers));
        let (restored, failed) = agents.restore().await;
        assert_eq!(restored, ["parent", "available", "outsider"]);
        assert_eq!(failed.len(), 2, "{failed:?}");
        assert!(
            failed.iter().any(|error| error.contains("missing")),
            "{failed:?}"
        );
        assert!(
            failed.iter().any(|error| error.contains("grandchild")),
            "{failed:?}"
        );
        let before = std::fs::read(agents_dir(&s.journal).join("agents.json")).unwrap();
        let error = agents.delete(Some("missing"), "grandchild").unwrap_err();
        assert!(error.to_string().contains("not a live agent"), "{error:#}");
        for unavailable in ["missing", "grandchild"] {
            let error = agents.caller("outsider").delete(unavailable).unwrap_err();
            assert!(error.to_string().contains("ancestors"), "{error:#}");
        }
        assert_eq!(
            std::fs::read(agents_dir(&s.journal).join("agents.json")).unwrap(),
            before
        );
        assert!(manifest(&s).iter().all(|spec| !spec.deleted));

        let by = if target == "parent" { ROOT } else { "parent" };
        let mut deleted = agents.caller(by).delete(target).unwrap();
        deleted.sort();
        let expected = if target == "parent" {
            vec!["available", "grandchild", "missing", "parent"]
        } else {
            vec!["grandchild", "missing"]
        };
        assert_eq!(deleted, expected, "target {target}");
        let remaining = if target == "parent" {
            vec!["outsider"]
        } else {
            vec!["available", "outsider", "parent"]
        };
        assert_eq!(names(&agents), remaining, "target {target}");
        for spec in manifest(&s) {
            assert_eq!(
                spec.deleted,
                expected.contains(&spec.name.as_str()),
                "target {target}: {spec:?}"
            );
            assert_eq!(
                spec.provider,
                ProviderId::new(
                    "mock",
                    if spec.name == "missing" {
                        "beta"
                    } else {
                        "alpha"
                    }
                )
            );
        }
        assert!(agents.shared.table.lock().unwrap().unopened.is_empty());
        agents.shutdown(bruh_core::process::GRACE).await;

        let reopened = attach(&s, available_only(&providers));
        let (_, failed) = reopened.restore().await;
        assert!(failed.is_empty(), "target {target}: {failed:?}");
        assert_eq!(names(&reopened), remaining, "target {target}");
        let replacement = reopened
            .create(ROOT, create_request("missing"))
            .await
            .unwrap();
        assert_eq!(replacement.provider, ProviderId::new("mock", "alpha"));
        reopened
            .create(ROOT, create_request("grandchild"))
            .await
            .unwrap();
        reopened.shutdown(bruh_core::process::GRACE).await;
    }
}

#[tokio::test]
async fn unreadable_manifest_is_not_overwritten_and_save_failures_emit_events() {
    let (s, providers) = setup();
    create(&s.agents, ROOT, "saved", "alpha").await;
    s.agents.shutdown(bruh_core::process::GRACE).await;

    let manifest_path = agents_dir(&s.journal).join(MANIFEST);
    let corrupt = b"[{\"name\": \"saved\", broken";
    std::fs::write(&manifest_path, corrupt).unwrap();

    let agents = attach(&s, available_only(&providers));
    let mut events = agents.events();
    let (restored, failed) = agents.restore().await;
    assert!(restored.is_empty());
    assert_eq!(failed.len(), 1, "{failed:?}");

    // Creating a new agent or shutting down must preserve the unreadable manifest
    // on disk and emit an Event::Error rather than silently overwriting it.
    agents.create(ROOT, create_request("fresh")).await.unwrap();
    assert_eq!(std::fs::read(&manifest_path).unwrap(), corrupt);
    let seen: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    assert!(
        seen.iter().any(|(who, ev)| who == ROOT
            && matches!(ev.as_ref(), Event::Error(msg) if msg.contains("unreadable manifest"))),
        "{seen:?}"
    );
    assert_eq!(agents.delete(None, "fresh").unwrap(), ["fresh"]);
    assert!(agents.entry("fresh").is_none());
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|(who, ev)| {
        who == ROOT && matches!(ev.as_ref(), Event::Error(msg) if msg.contains("unreadable manifest"))
    }));
    agents.shutdown(bruh_core::process::GRACE).await;
    assert_eq!(std::fs::read(&manifest_path).unwrap(), corrupt);

    // A write failure during save_manifest emits Event::Error on the agents event stream.
    let (s2, _) = setup();
    let mut events2 = s2.agents.events();
    let dir2 = agents_dir(&s2.journal);
    std::fs::create_dir_all(&dir2).unwrap();
    // Place a directory at `.agents.json.tmp` so File::create fails.
    std::fs::create_dir_all(dir2.join(format!(".{MANIFEST}.tmp"))).unwrap();
    s2.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    let seen2: Vec<_> = std::iter::from_fn(|| events2.try_recv().ok()).collect();
    assert!(
        seen2.iter().any(|(who, ev)| who == ROOT
            && matches!(ev.as_ref(), Event::Error(msg) if msg.contains("could not save"))),
        "{seen2:?}"
    );
    s2.agents.shutdown(bruh_core::process::GRACE).await;
}

/// Holds a restore at chosen points: building any of `gated` waits for its
/// own release, building `broken` fails, and opening `slow`'s journal holds
/// its lease until `broken` has failed, then a little longer. Counts every
/// attempt to open a journal, by agent.
struct Gated {
    inner: NamedInstances,
    gated: HashMap<&'static str, (tokio::sync::Notify, tokio::sync::Semaphore)>,
    broken: &'static str,
    slow: &'static str,
    failed: (std::sync::Mutex<bool>, std::sync::Condvar),
    opened: std::sync::Mutex<HashMap<String, usize>>,
    opening: tokio::sync::Notify,
}

impl Gated {
    fn new(providers: Providers, gated: &[&'static str]) -> Self {
        Self {
            inner: NamedInstances { providers },
            gated: gated
                .iter()
                .map(|name| {
                    let gate = (tokio::sync::Notify::new(), tokio::sync::Semaphore::new(0));
                    (*name, gate)
                })
                .collect(),
            broken: "",
            slow: "",
            failed: Default::default(),
            opened: Default::default(),
            opening: tokio::sync::Notify::new(),
        }
    }

    async fn building(&self, name: &str) {
        tokio::time::timeout(Duration::from_secs(5), self.gated[name].0.notified())
            .await
            .unwrap();
    }

    fn release(&self, name: &str) {
        self.gated[name].1.add_permits(1);
    }

    fn opened(&self, name: &str) -> usize {
        self.opened.lock().unwrap().get(name).copied().unwrap_or(0)
    }

    async fn until_opened(&self, name: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.opening.notified();
                if self.opened(name) > 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap();
    }
}

#[async_trait]
impl Factory for Gated {
    async fn build(&self, build: Build) -> Result<Agent> {
        if let Some((building, release)) = self.gated.get(build.spec.name.as_str()) {
            building.notify_one();
            release.acquire().await.unwrap().forget();
        }
        if build.spec.name == self.broken {
            let (failed, changed) = &self.failed;
            *failed.lock().unwrap() = true;
            changed.notify_all();
            bail!("{} cannot be built", self.broken);
        }
        self.inner.build(build).await
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.inner.create_journal(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        let name = path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .rsplit_once('-')
            .unwrap()
            .0
            .to_string();
        *self.opened.lock().unwrap().entry(name.clone()).or_default() += 1;
        let opened = self.inner.open_journal(path);
        self.opening.notify_waiters();
        let opened = opened?;
        if name == self.slow {
            let (failed, changed) = &self.failed;
            let failed = changed
                .wait_while(failed.lock().unwrap(), |failed| !*failed)
                .unwrap();
            drop(failed);
            // Long after a restore that did not wait for it has returned.
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(opened)
    }
}

fn agents_with(factory: Arc<Gated>, s: &Session) -> Agents {
    let agents = Agents::new(
        factory,
        Registry::new(),
        vec![],
        Limits {
            depth: 3,
            ..Limits::default()
        },
    );
    agents.attach_root(s.root.inbox(), Some(&s.journal));
    agents
}

/// `names`, created on the root and saved, with their journals.
async fn saved(s: &Session, names: &[&str]) -> HashMap<String, PathBuf> {
    for name in names {
        create(&s.agents, ROOT, name, "alpha").await;
    }
    s.agents.shutdown(bruh_core::process::GRACE).await;
    manifest(s)
        .into_iter()
        .map(|spec| (spec.name, spec.journal.unwrap()))
        .collect()
}

#[tokio::test]
async fn a_failed_restore_has_closed_the_journal_it_opened_ahead_before_it_returns() {
    let (s, providers) = setup();
    let journals = saved(&s, &["slow"]).await;
    let mut factory = Gated::new(providers, &[]);
    factory.broken = "slow";
    factory.slow = "slow";
    let agents = agents_with(Arc::new(factory), &s);
    let (restored, failed) = agents.restore().await;
    assert!(restored.is_empty());
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].contains("cannot be built"), "{failed:?}");
    // At once, not eventually: nothing still holds the journal.
    drop(open_unlisted(&journals["slow"]).unwrap());
}

#[tokio::test]
async fn a_message_during_restore_revives_an_agent_with_the_journal_restore_opened_for_it() {
    let (s, providers) = setup();
    saved(&s, &["first", "second"]).await;
    let factory = Arc::new(Gated::new(providers, &["first"]));
    let agents = agents_with(factory.clone(), &s);
    let restoring = tokio::spawn({
        let agents = agents.clone();
        async move { agents.restore().await }
    });
    // Restore is rebuilding `first`, with `second`'s journal open ahead.
    factory.building("first").await;
    factory.until_opened("second").await;
    agents.revive("second").await.unwrap();
    assert!(agents.entry("second").is_some());
    factory.release("first");
    let (mut restored, failed) = finished(restoring).await;
    assert!(failed.is_empty(), "{failed:?}");
    restored.sort();
    assert_eq!(restored, ["first", "second"]);
    assert_eq!(names(&agents), ["first", "second"]);
    assert!(agents.unopened().is_empty());
    assert_eq!(factory.opened("second"), 1);
}

#[tokio::test]
async fn restore_leaves_an_agent_a_message_is_reviving_to_that_revive() {
    let (s, providers) = setup();
    saved(&s, &["first", "second"]).await;
    let factory = Arc::new(Gated::new(providers, &["first", "second"]));
    let agents = agents_with(factory.clone(), &s);
    let restoring = tokio::spawn({
        let agents = agents.clone();
        async move { agents.restore().await }
    });
    factory.building("first").await;
    let reviving = tokio::spawn({
        let agents = agents.clone();
        async move { agents.revive("second").await }
    });
    factory.building("second").await;
    // Restore reaches `second` while its revive is still building it.
    factory.release("first");
    let (restored, failed) = finished(restoring).await;
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(restored, ["first"]);
    factory.release("second");
    reviving.await.unwrap().unwrap();
    assert_eq!(names(&agents), ["first", "second"]);
    assert!(agents.unopened().is_empty());
    assert_eq!(factory.opened("second"), 1);
}

#[tokio::test]
async fn deleting_during_a_restore_cannot_resurrect_the_agent() {
    let (s, providers) = setup();
    saved(&s, &["worker"]).await;
    let factory = Arc::new(Gated::new(providers, &["worker"]));
    let agents = agents_with(factory.clone(), &s);
    let restoring = tokio::spawn({
        let agents = agents.clone();
        async move { agents.restore().await }
    });
    factory.building("worker").await;
    assert_eq!(agents.delete(None, "worker").unwrap(), ["worker"]);
    factory.release("worker");
    assert!(finished(restoring).await.0.is_empty());
    assert!(agents.entry("worker").is_none());
    assert!(agents.unopened().is_empty());
    assert!(manifest(&s)[0].deleted);
}

#[tokio::test]
async fn a_cancelled_restore_lets_go_of_the_journals_it_opened_ahead() {
    let (s, providers) = setup();
    let journals = saved(&s, &["first", "second"]).await;
    let factory = Arc::new(Gated::new(providers, &["first"]));
    let agents = agents_with(factory.clone(), &s);
    let restoring = tokio::spawn({
        let agents = agents.clone();
        async move { agents.restore().await }
    });
    factory.building("first").await;
    factory.until_opened("second").await;
    restoring.abort();
    assert!(restoring.await.unwrap_err().is_cancelled());
    // Once their opens finish, nothing holds the journal of the agent the
    // restore was rebuilding, nor of the one it never reached.
    for name in ["first", "second"] {
        tokio::time::timeout(Duration::from_secs(5), async {
            while open_unlisted(&journals[name]).is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{name}'s journal is still held"));
    }
}

#[tokio::test]
async fn a_cancelled_restore_leaves_a_revive_the_journal_it_opened_for_it() {
    let (s, providers) = setup();
    saved(&s, &["first", "second"]).await;
    let factory = Arc::new(Gated::new(providers, &["first", "second"]));
    let agents = agents_with(factory.clone(), &s);
    let restoring = tokio::spawn({
        let agents = agents.clone();
        async move { agents.restore().await }
    });
    factory.building("first").await;
    factory.until_opened("second").await;
    let reviving = tokio::spawn({
        let agents = agents.clone();
        async move { agents.revive("second").await }
    });
    factory.building("second").await;
    restoring.abort();
    assert!(restoring.await.unwrap_err().is_cancelled());
    factory.release("second");
    tokio::time::timeout(Duration::from_secs(5), reviving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(agents.entry("second").is_some());
    assert_eq!(factory.opened("second"), 1);
}

#[tokio::test]
async fn restore_opens_nothing_ahead_for_an_agent_a_message_has_revived() {
    let (s, providers) = setup();
    saved(&s, &["first", "a", "b", "c", "d", "last"]).await;
    let factory = Arc::new(Gated::new(providers, &["first"]));
    let agents = agents_with(factory.clone(), &s);
    let restoring = tokio::spawn({
        let agents = agents.clone();
        async move { agents.restore().await }
    });
    factory.building("first").await;
    // Beyond what restore has opened ahead so far.
    assert_eq!(factory.opened("last"), 0);
    agents.revive("last").await.unwrap();
    factory.release("first");
    let (restored, failed) = finished(restoring).await;
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(restored, ["first", "a", "b", "c", "d", "last"]);
    assert_eq!(names(&agents), ["a", "b", "c", "d", "first", "last"]);
    assert_eq!(factory.opened("last"), 1, "opened once, by the revive");
}

async fn finished(
    restoring: tokio::task::JoinHandle<(Vec<String>, Vec<String>)>,
) -> (Vec<String>, Vec<String>) {
    tokio::time::timeout(Duration::from_secs(5), restoring)
        .await
        .expect("restore finished")
        .unwrap()
}
