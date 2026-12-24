use super::*;
use bruh_core::session_store::SessionStore;

fn deferred_agent(
    store: Arc<dyn SessionStore>,
    path: PathBuf,
    cwd: &Path,
    steps: Vec<Vec<Item>>,
) -> Agent {
    let agent = Agent::new(
        Arc::new(Script(Mutex::new(steps.into()))),
        Registry::new(),
        ToolCtx { cwd: cwd.into() },
    );
    let meta = Meta {
        provider: agent.provider_id(),
        model: agent.model().into(),
        cwd: cwd.display().to_string(),
    };
    let (writer, _) = bruh_core::session_store::deferred(store, path, meta);
    agent.with_session(Box::new(writer))
}

// Linux only: APFS refuses to create a non-UTF-8 name (EILSEQ).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn non_utf8_journal_paths_cannot_enter_scope_through_lossy_aliases() {
    use std::os::unix::ffi::OsStringExt as _;

    let temp = tempfile::tempdir().unwrap();
    let invalid = temp
        .path()
        .join(std::ffi::OsString::from_vec(b"sessions-\xff".to_vec()));
    std::fs::create_dir(&invalid).unwrap();
    let lossy = PathBuf::from(invalid.to_string_lossy().as_ref());
    assert_ne!(invalid, lossy);
    let directory = Directory::new(&lossy).unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(temp.path()).unwrap());
    let path = invalid.join("target.jsonl");
    let target = deferred_agent(store, path.clone(), temp.path(), vec![]);
    let recipient = target.inbox().recipient();
    assert_eq!(recipient.identity().session.as_ref(), Some(&path));
    let mut valid = recipient.identity().clone();
    valid.session = Some(lossy.join("target.jsonl"));
    assert!(directory.supports(&valid));
    assert_eq!(
        directory.journal_id(&path).unwrap_err().to_string(),
        "session path must be UTF-8"
    );
    assert!(!directory.supports(recipient.identity()));
    let error = directory
        .register(recipient)
        .await
        .err()
        .expect("non-UTF-8 journal acquired a messaging owner");
    assert_eq!(
        error.to_string(),
        "recipient session is outside messaging scope"
    );
    assert!(directory.owners().unwrap().is_empty());
    assert!(!path.exists());
}

#[tokio::test]
async fn symlinked_home_and_sessions_support_real_deferred_owners_and_aliased_targets() {
    for sessions_link in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let real_home = temp.path().join("real-home");
        std::fs::create_dir(&real_home).unwrap();
        let home = if sessions_link {
            real_home.clone()
        } else {
            let alias = temp.path().join("linked-home");
            std::os::unix::fs::symlink(&real_home, &alias).unwrap();
            alias
        };
        let store_home = home.join(".bruh");
        if sessions_link {
            std::fs::create_dir(&store_home).unwrap();
            let real_sessions = temp.path().join("real-sessions");
            std::fs::create_dir(&real_sessions).unwrap();
            std::os::unix::fs::symlink(&real_sessions, store_home.join("sessions")).unwrap();
        }
        let sessions = store_home.join("sessions");
        let directory = Directory::new(&sessions).unwrap();
        let canonical = Directory::new(sessions.canonicalize().unwrap()).unwrap();
        let store: Arc<dyn SessionStore> =
            Arc::new(bruh_session_store::LocalStore::new(&store_home).unwrap());
        let source_path = sessions.join("source.jsonl");
        let target_path = sessions.join("target.jsonl");
        let mut source = deferred_agent(
            store.clone(),
            source_path.clone(),
            temp.path(),
            vec![vec![Item::assistant("source materialized")]],
        );
        let mut target = deferred_agent(
            store,
            target_path.clone(),
            temp.path(),
            vec![
                vec![Item::assistant("alias final")],
                vec![Item::assistant("canonical final")],
            ],
        );
        let source_inbox = source.inbox();
        let target_inbox = target.inbox();
        let source_identity = source_inbox.recipient().identity().clone();
        let target_identity = target_inbox.recipient().identity().clone();
        assert_eq!(
            source_identity.session.as_ref(),
            Some(&canonical.sessions.join("source.jsonl"))
        );
        assert_eq!(
            target_identity.session.as_ref(),
            Some(&canonical.sessions.join("target.jsonl"))
        );
        assert!(!source_path.exists() && !target_path.exists());
        let mut lexical = source_identity.clone();
        lexical.session = Some(source_path.clone());
        assert_ne!(lexical, source_identity);
        assert!(directory.supports(&lexical));
        assert_eq!(
            directory.target(source_path.to_str().unwrap()).unwrap(),
            canonical
                .target(source_identity.session.as_ref().unwrap().to_str().unwrap())
                .unwrap()
        );
        assert!(directory.supports(&source_identity));
        assert!(canonical.supports(&target_identity));
        let source_owner = directory.register(source_inbox.recipient()).await.unwrap();
        let target_owner = canonical.register(target_inbox.recipient()).await.unwrap();
        let scope = directory.scope(source_inbox.clone());
        let root = scope.grant().unwrap();
        let frozen = root.snapshot().unwrap();
        let receipt = frozen
            .send(target_path.to_str().unwrap(), "first question", true)
            .await
            .unwrap();
        assert_eq!(receipt.recipient, target_identity);
        assert_eq!(
            canonical
                .entry(&receipt.request_id)
                .unwrap()
                .envelope
                .source
                .identity,
            source_identity
        );
        assert!(!target_path.exists());
        run(&mut target).await;
        assert_eq!(
            frozen.wait(&receipt.request_id).await.unwrap().text,
            "alias final"
        );
        assert!(target_path.is_file());
        assert!(canonical.supports(&target_identity));
        source_inbox.push_user("materialize source");
        run(&mut source).await;
        assert_eq!(source.inbox().recipient().identity(), &source_identity);
        assert_eq!(target.inbox().recipient().identity(), &target_identity);
        assert!(frozen.snapshot().is_some());
        let second = root
            .snapshot()
            .unwrap()
            .send(
                canonical.sessions.join("target.jsonl").to_str().unwrap(),
                "second question",
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            canonical
                .entry(&second.request_id)
                .unwrap()
                .envelope
                .source
                .identity,
            source_identity
        );
        run(&mut target).await;
        assert_eq!(
            frozen.wait(&second.request_id).await.unwrap().text,
            "canonical final"
        );
        assert_eq!(directory.owners().unwrap().len(), 2);
        drop(source_owner);
        drop(target_owner);
    }
}

#[tokio::test]
async fn deferred_aliases_cannot_escape_the_canonical_session_directory() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let directory = Directory::new(home.join("sessions")).unwrap();
    let store: Arc<dyn SessionStore> =
        Arc::new(bruh_session_store::LocalStore::new(&home).unwrap());
    let outside = tempfile::tempdir().unwrap();
    let parent_alias = temp.path().join("outside-alias");
    std::os::unix::fs::symlink(outside.path(), &parent_alias).unwrap();
    let outside_file = outside.path().join("existing.jsonl");
    std::fs::write(&outside_file, "not read by messaging").unwrap();
    let escape = directory.sessions.join("escaped.jsonl");
    std::os::unix::fs::symlink(&outside_file, &escape).unwrap();
    let dangling = directory.sessions.join("dangling.jsonl");
    std::os::unix::fs::symlink(outside.path().join("missing.jsonl"), &dangling).unwrap();
    let ordinary = directory.sessions.join("ordinary.jsonl");
    std::fs::write(&ordinary, "not read by messaging").unwrap();
    let within = directory.sessions.join("same-root-link.jsonl");
    std::os::unix::fs::symlink(&ordinary, &within).unwrap();
    for path in [
        outside.path().join("deferred.jsonl"),
        parent_alias.join("deferred.jsonl"),
        escape,
        dangling,
        within,
    ] {
        let agent = deferred_agent(store.clone(), path.clone(), temp.path(), vec![]);
        let inbox = agent.inbox();
        assert!(
            !directory.supports(inbox.recipient().identity()),
            "{}",
            path.display()
        );
        assert!(directory.target(path.to_str().unwrap()).is_err());
        assert!(directory.register(inbox.recipient()).await.is_err());
        assert!(directory.scope(inbox).grant().is_err());
    }
    assert!(!outside.path().join("deferred.jsonl").exists());
    assert!(directory.owners().unwrap().is_empty());
}

#[tokio::test]
async fn retargeting_a_directory_alias_does_not_rebind_existing_source_or_recipient_authority() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let sessions = home.join("sessions");
    let directory = Directory::new(&sessions).unwrap();
    let alias = temp.path().join("session-alias");
    std::os::unix::fs::symlink(&sessions, &alias).unwrap();
    let store: Arc<dyn SessionStore> =
        Arc::new(bruh_session_store::LocalStore::new(&home).unwrap());
    let mut source = deferred_agent(
        store.clone(),
        alias.join("source.jsonl"),
        temp.path(),
        vec![vec![Item::assistant("source survived retarget")]],
    );
    let mut target = deferred_agent(
        store,
        directory.sessions.join("target.jsonl"),
        temp.path(),
        vec![vec![Item::assistant("target survived retarget")]],
    );
    let target_inbox = target.inbox();
    let target_identity = target_inbox.recipient().identity().clone();
    let target_registration = directory.register(target_inbox.recipient()).await.unwrap();
    let inbox = source.inbox();
    let identity = inbox.recipient().identity().clone();
    assert_eq!(
        identity.session.as_ref(),
        Some(&directory.sessions.join("source.jsonl"))
    );
    let registration = directory.register(inbox.recipient()).await.unwrap();
    let scope = directory.scope(inbox.clone());
    let root = scope.grant().unwrap();
    let frozen = root.snapshot().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(outside.path(), &alias).unwrap();
    assert!(directory.supports(&identity));
    assert_eq!(inbox.recipient().identity(), &identity);
    assert!(frozen.snapshot().is_some());
    let mut lexical = identity.clone();
    lexical.session = Some(alias.join("source.jsonl"));
    assert!(!directory.supports(&lexical));
    assert!(
        directory
            .external()
            .send_with_id(
                "escape",
                lexical.session.as_ref().unwrap().to_str().unwrap(),
                "must not run outside",
                true
            )
            .await
            .is_err()
    );
    assert!(inbox.is_empty());
    assert!(directory.entry("escape").is_err());
    assert!(!outside.path().join("source.jsonl").exists());
    let receipt = frozen
        .send(
            target_identity.session.as_ref().unwrap().to_str().unwrap(),
            "from the original source",
            true,
        )
        .await
        .unwrap();
    assert_eq!(receipt.recipient, target_identity);
    assert_eq!(
        directory.entry(&receipt.request_id).unwrap().envelope,
        Envelope {
            request_id: receipt.request_id.clone(),
            source: Source {
                identity: identity.clone(),
                agent: "root".into(),
            },
            kind: Kind::Request,
            message: "from the original source".into(),
        }
    );
    assert_eq!(target_inbox.delivery().inputs.len(), 1);
    assert!(inbox.is_empty());
    run(&mut target).await;
    let outcome = frozen.wait(&receipt.request_id).await.unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Completed);
    assert_eq!(outcome.text, "target survived retarget");
    let saved = directory.entry(&receipt.request_id).unwrap();
    assert!(saved.acceptance.is_some());
    assert_eq!(saved.outcome, Some(outcome));
    let external = directory.external();
    let original = external
        .send(
            identity.session.as_ref().unwrap().to_str().unwrap(),
            "to the original recipient",
            true,
        )
        .await
        .unwrap();
    assert_eq!(original.recipient, identity);
    assert_eq!(inbox.delivery().inputs.len(), 1);
    assert!(target_inbox.is_empty());
    run(&mut source).await;
    let outcome = external.wait(&original.request_id).await.unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Completed);
    assert_eq!(outcome.text, "source survived retarget");
    let saved = directory.entry(&original.request_id).unwrap();
    assert!(saved.acceptance.is_some());
    assert_eq!(saved.outcome, Some(outcome));
    for agent in [&source, &target] {
        assert!(agent.inbox().is_empty());
        assert_eq!(agent.human_turns(), 0);
        assert_eq!(
            agent
                .items()
                .iter()
                .filter(|item| matches!(
                    item,
                    Item::Message {
                        origin: Some(MessageOrigin::Agent),
                        ..
                    }
                ))
                .count(),
            1
        );
    }
    assert!(identity.session.as_ref().unwrap().is_file());
    assert!(target_identity.session.as_ref().unwrap().is_file());
    assert!(!outside.path().join("source.jsonl").exists());
    assert!(!outside.path().join("target.jsonl").exists());
    drop(target_registration);
    drop(registration);
}
