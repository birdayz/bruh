use super::*;
use bruh_core::messaging::{OutcomeStatus, SessionMessenger as _};
use bruh_core::session::Meta;
use bruh_core::tool::{Async, Concurrency, ToolDef};
use tokio::sync::{Notify, Semaphore};

#[test]
fn absolute_session_directory_options_preserve_alias_spelling_and_missing_paths() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let sessions = root.path().join("sessions");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&sessions).unwrap();
    let alias = root.path().join("sessions-alias");
    std::os::unix::fs::symlink(&sessions, &alias).unwrap();
    for directory in [alias.clone(), root.path().join("not-created")] {
        let options = Options::new(
            "127.0.0.1:7777".parse().unwrap(),
            project.clone(),
            directory.clone(),
            TOKEN.into(),
        )
        .unwrap();
        assert_eq!(options.directory, directory);
    }
    assert_ne!(alias, alias.canonicalize().unwrap());
    assert!(!root.path().join("not-created").exists());
}

// Linux only: APFS refuses to create a non-UTF-8 name (EILSEQ).
#[cfg(target_os = "linux")]
#[test]
fn non_utf8_session_directories_are_rejected_before_conversations() {
    use std::os::unix::ffi::OsStringExt as _;

    let process_cwd = std::env::current_dir().unwrap();
    let root = tempfile::Builder::new()
        .prefix(".bruh-non-utf8-web-")
        .tempdir_in(&process_cwd)
        .unwrap();
    let project = root.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let invalid = root
        .path()
        .join(std::ffi::OsString::from_vec(b"sessions-\xff".to_vec()));
    std::fs::create_dir(&invalid).unwrap();
    let absent = root
        .path()
        .join(std::ffi::OsString::from_vec(b"missing-\xfe".to_vec()));
    let alias = root.path().join("sessions-alias");
    std::os::unix::fs::symlink(&invalid, &alias).unwrap();
    assert!(alias.to_str().is_some());
    assert!(alias.canonicalize().unwrap().to_str().is_none());
    for directory in [
        invalid.clone(),
        invalid.join("not-created"),
        invalid.strip_prefix(&process_cwd).unwrap().to_path_buf(),
        absent.clone(),
        absent.strip_prefix(&process_cwd).unwrap().to_path_buf(),
        alias.clone(),
        alias.join("not-created"),
        alias
            .strip_prefix(&process_cwd)
            .unwrap()
            .join("not-created"),
    ] {
        let result = Options::new(
            "127.0.0.1:7777".parse().unwrap(),
            project.clone(),
            directory,
            TOKEN.into(),
        );
        let error = result
            .err()
            .expect("non-UTF-8 session directory was accepted");
        assert_eq!(
            error.to_string(),
            "web session directory must resolve to a UTF-8 path"
        );
        assert_eq!(std::fs::read_dir(&invalid).unwrap().count(), 0);
        assert!(!absent.exists());
    }
}

#[tokio::test]
async fn relative_session_directory_supports_web_messaging_and_persisted_reopen() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let process_cwd = std::env::current_dir().unwrap();
        let root = tempfile::Builder::new()
            .prefix(".bruh-relative-web-")
            .tempdir_in(&process_cwd)
            .unwrap();
        let relative = root
            .path()
            .strip_prefix(&process_cwd)
            .unwrap()
            .join("sessions");
        assert!(!relative.is_absolute());
        let sessions = process_cwd.join(&relative);
        let project = root.path().join("different-project");
        std::fs::create_dir(&project).unwrap();
        let wrong_directory = project.join(&relative);
        let (_catalog_home, base, closed) = fixture(json!([{"text":"relative final"}]));
        let options = Options::new(
            base.options.listen,
            project.clone(),
            relative.clone(),
            TOKEN.into(),
        )
        .unwrap();
        assert_eq!(options.directory, sessions);
        assert_eq!(options.cwd, project);
        assert!(!sessions.exists());
        let server = Server::new(base.factory.clone(), base.store.clone(), options);
        let id = create(&server).await;
        let path = server.path(&id).unwrap();
        assert_eq!(path.parent(), Some(sessions.as_path()));
        let target = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let conversation = server.hub.live(&id).unwrap();
        let snapshot = conversation.capture().unwrap();
        assert_eq!(snapshot.session_path.as_ref(), Some(&path));
        assert_eq!(snapshot.cwd, project);
        let directory =
            crate::session_messaging::Directory::new(&server.options.directory).unwrap();
        let owners = directory.owners().unwrap();
        assert_eq!(owners.len(), 1);
        let original_owner = owners.into_iter().next().unwrap();
        assert_eq!(original_owner.identity.session.as_ref(), Some(&path));
        let source = Agent::new(
            server.factory.provider(None).unwrap(),
            bruh_core::Registry::new(),
            ToolCtx {
                cwd: project.clone(),
            },
        );
        let source_path = sessions.join("native-source.jsonl");
        let meta = Meta {
            provider: source.provider_id(),
            model: source.model().into(),
            cwd: project.display().to_string(),
        };
        let source = source.with_session(server.store.create(&source_path, &meta).unwrap());
        let source_registration = directory
            .register(source.inbox().recipient())
            .await
            .unwrap();
        let source_client = directory
            .grant(source.inbox().sender(bruh_agents::ROOT))
            .unwrap();
        let receipt = source_client
            .send(&target, "first relative question", true)
            .await
            .unwrap();
        let outcome = source_client.wait(&receipt.request_id).await.unwrap();
        assert_eq!(outcome.status, OutcomeStatus::Completed);
        assert_eq!(outcome.text, "relative final");
        assert_eq!(receipt.recipient, original_owner.identity);
        assert!(path.is_file());
        assert!(
            sessions
                .join(".messaging/ledger")
                .join(format!("{}.json", receipt.request_id))
                .is_file()
        );
        assert!(!wrong_directory.exists());
        let owners = directory.owners().unwrap();
        assert_eq!(owners.len(), 2);
        assert!(
            owners
                .iter()
                .all(|owner| owner.identity.session.as_ref().unwrap().parent()
                    == Some(sessions.as_path()))
        );
        let source_socket = owners
            .iter()
            .find(|owner| owner.id == "native-source")
            .unwrap()
            .socket
            .clone();
        let catalog = server.store.metadata(&path).unwrap();
        assert_eq!(catalog.path, path);
        assert_eq!(catalog.meta.cwd, project.display().to_string());
        let in_use = server
            .store
            .open_and_load(&path)
            .err()
            .expect("live web journal allowed a second writer");
        assert!(
            in_use
                .chain()
                .any(|error| error.is::<bruh_core::session::InUse>())
        );
        server.close().await;
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert!(!original_owner.socket.exists());
        assert_eq!(directory.owners().unwrap().len(), 1);
        let (writer, loaded) = server.store.open_and_load(&path).unwrap();
        assert_eq!(loaded.meta.cwd, project.display().to_string());
        let received = loaded.items.iter().any(|item| {
            matches!(item, bruh_core::Item::Message {
            origin: Some(bruh_core::item::MessageOrigin::Agent), text, ..
        } if text.contains("first relative question"))
        });
        assert!(received);
        assert!(
            loaded
                .items
                .iter()
                .any(|item| item == &bruh_core::Item::assistant("relative final"))
        );
        drop(writer);
        assert_eq!(
            source_client.wait(&receipt.request_id).await.unwrap(),
            outcome
        );
        let options =
            Options::new(base.options.listen, project.clone(), relative, TOKEN.into()).unwrap();
        assert_eq!(options.directory, sessions);
        let reopened = Server::new(base.factory.clone(), base.store.clone(), options);
        let mut tab = watch(&reopened, &id).await;
        let restored = next(&mut tab).await;
        assert_eq!(restored["snapshot"]["conversationId"], id);
        assert!(restored.to_string().contains("first relative question"));
        assert!(restored.to_string().contains("relative final"));
        assert_eq!(reopened.path(&id).unwrap(), path);
        let capture = reopened.hub.live(&id).unwrap().capture().unwrap();
        assert_eq!(capture.session_path.as_ref(), Some(&path));
        assert_eq!(capture.cwd, project);
        let owners = directory.owners().unwrap();
        assert_eq!(owners.len(), 2);
        let restored_owner = owners.iter().find(|owner| owner.id == target).unwrap();
        assert_ne!(restored_owner.identity, original_owner.identity);
        assert_eq!(restored_owner.identity.session.as_ref(), Some(&path));
        let in_use = reopened
            .store
            .open_and_load(&path)
            .err()
            .expect("reopened web journal allowed a second writer");
        assert!(
            in_use
                .chain()
                .any(|error| error.is::<bruh_core::session::InUse>())
        );
        let second = source_client
            .send(&target, "question after reopen", true)
            .await
            .unwrap();
        assert_eq!(second.recipient, restored_owner.identity);
        let reply = source_client.wait(&second.request_id).await.unwrap();
        assert_eq!(reply.status, OutcomeStatus::Completed);
        assert_eq!(reply.text, "relative final");
        assert_eq!(
            source_client.wait(&receipt.request_id).await.unwrap(),
            outcome
        );
        close_tab(tab).await;
        reopened.close().await;
        assert_eq!(closed.load(Ordering::SeqCst), 2);
        assert!(!restored_owner.socket.exists());
        assert!(!wrong_directory.exists());
        assert_eq!(directory.owners().unwrap().len(), 1);
        source_registration.close().await;
        drop(source_client);
        drop(source);
        assert!(!source_socket.exists());
        assert!(directory.owners().unwrap().is_empty());
        assert!(reopened.store.open_and_load(&path).is_ok());
        assert!(reopened.store.open_and_load(&source_path).is_ok());
        base.close().await;
    })
    .await
    .expect("relative web session directory lifecycle timed out");
}

#[tokio::test]
async fn public_rpc_routes_never_grant_private_session_messaging_authority() {
    let (_temp, server, closed) = fixture(json!([{"text":"private final"}]));
    let id = create(&server).await;
    let target = server
        .path(&id)
        .unwrap()
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let directory =
        crate::session_messaging::Directory::new(server.options.directory.clone()).unwrap();
    assert_eq!(directory.owners().unwrap().len(), 1);
    let source = Agent::new(
        Arc::new(Mock::new(
            serde_json::from_value(json!({"steps":[]})).unwrap(),
        )),
        bruh_core::Registry::new(),
        ToolCtx {
            cwd: server.options.cwd.clone(),
        },
    );
    let meta = Meta {
        provider: source.provider_id(),
        model: source.model().into(),
        cwd: server.options.cwd.display().to_string(),
    };
    let source = source.with_session(
        server
            .store
            .create(&server.path("private-source").unwrap(), &meta)
            .unwrap(),
    );
    let source_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let source_client = directory
        .grant(source.inbox().sender(bruh_agents::ROOT))
        .unwrap();
    let receipt = source_client
        .send(&target, "private question", true)
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(20),
            source_client.wait(&receipt.request_id)
        )
        .await
        .unwrap()
        .unwrap()
        .text,
        "private final"
    );
    let records = server.options.directory.join(".messaging");
    let owner: Value = serde_json::from_slice(
        &std::fs::read(records.join("owners").join(format!("{target}.json"))).unwrap(),
    )
    .unwrap();
    let grant = std::fs::read_dir(records.join("grants"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    for (method, message) in [
        (
            "SendSessionMessage",
            json!({
                "requestId":"public-request",
                "target":target,
                "ownerToken":owner["token"],
                "sourceGrant":grant,
                "message":"must not be delivered",
                "request":true
            }),
        ),
        (
            "WaitSessionMessage",
            json!({"requestId":receipt.request_id,"ownerToken":owner["token"],"sourceGrant":grant}),
        ),
        ("ValidateSessionMessageSource", json!({"grant":grant})),
        (
            "AuthorizeSessionMessage",
            json!({
                "grant":grant,
                "requestId":"public-authorization",
                "recipient":{
                    "owner":owner["identity"]["owner"],
                    "generation":owner["identity"]["generation"].as_u64().unwrap().to_string(),
                    "sessionPath":owner["identity"]["session"]
                },
                "kind":"SESSION_MESSAGE_KIND_REQUEST",
                "message":"must not be authorized"
            }),
        ),
    ] {
        assert_eq!(
            rpc(&server, method, message).await.unwrap_err(),
            "permission_denied",
            "public {method} must refuse even an authenticated browser"
        );
    }
    assert_eq!(directory.owners().unwrap().len(), 2);
    server.close().await;
    source_registration.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    assert!(directory.owners().unwrap().is_empty());
}

#[tokio::test]
async fn native_typescript_uses_live_scoped_owners_and_reads_durable_final_replies() {
    use bruh_core::item::MessageOrigin;
    use bruh_core::session_store::SessionStore as _;

    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(temp.path()).unwrap());
    let sessions = temp.path().join("sessions");
    let make_agent = |id: &str, steps: Value| {
        let cwd = temp.path().join(format!("{id}-project"));
        std::fs::create_dir(&cwd).unwrap();
        let agent = Agent::new(
            Arc::new(Mock::new(
                serde_json::from_value(json!({"steps":steps})).unwrap(),
            )),
            bruh_core::Registry::new(),
            ToolCtx { cwd: cwd.clone() },
        );
        let meta = Meta {
            provider: agent.provider_id(),
            model: agent.model().into(),
            cwd: cwd.display().to_string(),
        };
        agent.with_session(
            store
                .create(&sessions.join(format!("{id}.jsonl")), &meta)
                .unwrap(),
        )
    };
    let source = make_agent("source", json!([]));
    let target = make_agent(
        "target",
        json!([
            {"text":"durable final"},
            {"text":"durable final"},
            {"text":"durable final"},
            {"text":"durable final"}
        ]),
    );
    let source_inbox = source.inbox();
    let directory = crate::session_messaging::Directory::new(&sessions).unwrap();
    let source_registration = directory.register(source_inbox.recipient()).await.unwrap();
    let target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let scope = directory.scope(source_inbox.clone());
    let wrapped_inbox = source_inbox.clone();
    let host = Arc::new(
        bruh_script::HarnessHost::new(
            bruh_core::provider::Providers::new(),
            source_inbox,
            Some(store.clone()),
        )
        .with_messenger(Arc::new(scope.grant().unwrap())),
    );
    let (source_root, source_run) = bruh_core::driver::start_owned(source);
    let source_task = tokio::spawn(source_run);
    let (target_root, target_run) = bruh_core::driver::start_owned(target);
    let target_task = tokio::spawn(target_run);
    let project = serde_json::to_string(&temp.path().join("target-project")).unwrap();
    let execution = tokio::time::timeout(
        Duration::from_secs(20),
        bruh_script::execute(
            format!(
                "const page=await sessions.search({{project:{project}}}); \
                 if(page.sessions.length!==1)throw new Error('target catalog mismatch'); \
                 const id=page.sessions[0].id; \
                 const note=await sessions.send({{id,message:'native note'}}); \
                 const receipt=await sessions.send({{id,message:'native question',request:true}}); \
                 const reply=await sessions.wait({{requestId:receipt.requestId}}); \
                 const answer=await sessions.ask({{id,message:'native follow-up'}}); \
                 return {{note,receipt,reply,answer}};"
            ),
            host.clone(),
            bruh_script::Limits::default(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(execution.value["note"]["kind"], "note");
    for field in ["reply", "answer"] {
        assert_eq!(execution.value[field]["status"], "completed");
        assert_eq!(execution.value[field]["text"], "durable final");
    }
    assert_ne!(
        execution.value["reply"]["requestId"],
        execution.value["answer"]["requestId"]
    );
    assert!(
        !execution
            .value
            .to_string()
            .contains(&temp.path().display().to_string())
    );
    // Through the host a conversation installs (schedules around the
    // harness), a request sent without waiting shows as sent, with the
    // receipt's id sessions.wait takes.
    let (_server_dir, server, _) = crate::tests::fixture(json!([]));
    let wrapped = crate::schedules::with_schedules(
        &server,
        host.clone(),
        wrapped_inbox,
        temp.path().display().to_string(),
    );
    let target_id = bruh_core::switching::session_handle(&sessions.join("target.jsonl"));
    let (receipt, effects) = wrapped
        .call_with_effects(
            "sessions.send",
            json!({"id": target_id, "message": "wrapped request", "request": true}),
        )
        .await;
    let receipt = receipt.unwrap();
    let [bruh_core::execution::HostEffect::Message(sent)] = effects.as_slice() else {
        panic!("{effects:?}")
    };
    assert_eq!(
        (
            &sent.to,
            sent.kind,
            sent.request.as_str(),
            sent.body.as_str(),
            sent.awaited,
            &sent.outcome
        ),
        (
            &bruh_core::tool::MessageTarget::Session {
                id: target_id.clone(),
                title: String::new()
            },
            bruh_core::tool::MessageKind::Request,
            receipt["requestId"].as_str().unwrap(),
            "wrapped request",
            false,
            &None
        )
    );
    let request_id = execution.value["receipt"]["requestId"].as_str().unwrap();
    target_registration.close().await;
    let durable = bruh_script::execute(
        format!(
            "return await sessions.wait({{requestId:{}}});",
            serde_json::to_string(request_id).unwrap()
        ),
        host,
        bruh_script::Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(durable.value, execution.value["reply"]);
    drop(source_root);
    drop(target_root);
    let source = source_task.await.unwrap();
    let target = target_task.await.unwrap();
    assert_eq!(target.human_turns(), 0);
    // Each arrives headed with who sent it, from which session: the source's
    // own catalog id, which the target can read or answer.
    let source_id = bruh_core::switching::session_handle(&sessions.join("source.jsonl"));
    for (text, kind) in [
        ("native note", "note"),
        ("native question", "request"),
        ("native follow-up", "request"),
    ] {
        let received = target
            .items()
            .iter()
            .find_map(|item| match item {
                bruh_core::Item::Message {
                    text: received,
                    origin: Some(MessageOrigin::Agent),
                    ..
                } if received.ends_with(text) => Some(received.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("target did not receive {text}"));
        let (header, body) = received.split_once('\n').unwrap();
        assert_eq!(body, text);
        assert!(
            header.starts_with(&format!("[session {kind} #")),
            "{header}"
        );
        assert!(header.ends_with(&format!(" ({source_id})]")), "{header}");
        let sender = crate::sender::sender(&received).unwrap();
        assert_eq!(
            (
                sender.session.as_str(),
                sender.remote,
                sender.header.as_str()
            ),
            (source_id.as_str(), true, &received[..header.len() + 1])
        );
    }
    source_registration.close().await;
    drop((scope, source, target));
    assert!(directory.owners().unwrap().is_empty());
}

#[tokio::test]
async fn messaging_setup_failures_and_unsupported_ids_open_without_messaging() {
    for case in ["directory-failure", "register-failure", "review.v2"] {
        let (_temp, server, closed) = fixture(json!([{"text": "still works"}]));
        let id = case;
        let path = server.path(id).unwrap();
        let provider = server.factory.provider(None).unwrap();
        let meta = Meta {
            provider: provider.id(),
            model: provider.default_model().into(),
            cwd: server.options.cwd.display().to_string(),
        };
        drop(bruh_session_store::create_unlisted(&path, &meta).unwrap());
        if case == "register-failure" {
            let _directory =
                crate::session_messaging::Directory::new(server.options.directory.clone()).unwrap();
            std::fs::create_dir(
                server
                    .options
                    .directory
                    .join(".messaging/owners")
                    .join(format!(
                        "{}.json",
                        path.file_stem().unwrap().to_str().unwrap()
                    )),
            )
            .unwrap();
        } else if case == "directory-failure" {
            std::fs::write(
                server.options.directory.join(".messaging"),
                "not a directory",
            )
            .unwrap();
        }
        let mut tab = watch(&server, id).await;
        let snapshot = next(&mut tab).await;
        assert_eq!(snapshot["snapshot"]["conversationId"], id);
        send(&server, id, "hello without messaging").await;
        until(&mut tab, turn_ended("root")).await;
        drop(tab);
        if case == "review.v2" {
            let directory =
                crate::session_messaging::Directory::new(server.options.directory.clone()).unwrap();
            assert!(
                directory.owners().unwrap().is_empty(),
                "{case} should not advertise a messaging owner"
            );
        }
        server.close().await;
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert!(
            bruh_session_store::open_unlisted(&path).is_ok(),
            "{case}: close did not release its writer lease"
        );
    }
}

#[tokio::test]
async fn prepared_setup_failure_closes_resources_and_releases_the_existing_writer() {
    let (_temp, server, closed) = fixture(json!([]));
    let source = create(&server).await;
    let key = uuid::Uuid::new_v4().to_string();
    let reply = ok(
        &server,
        "ForkConversation",
        json!({"sourceConversationId": source, "idempotencyKey": key}),
    )
    .await;
    let destination = reply["id"].as_str().unwrap();
    let path = server.path(destination).unwrap();
    server.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 2);
    let mut metadata = bruh_session_store::fork_metadata(&path).unwrap().unwrap();
    metadata.provenance.record_count = 1;
    std::fs::write(
        path.with_extension("fork.json"),
        serde_json::to_vec(&metadata).unwrap(),
    )
    .unwrap();
    let opened =
        crate::conversation::Conversation::open(&server, destination.into(), None, None).await;
    assert!(opened.is_err());
    assert_eq!(
        closed.load(Ordering::SeqCst),
        3,
        "setup error skipped asynchronous resources cleanup"
    );
    assert!(
        bruh_session_store::open_unlisted(&path).is_ok(),
        "failed setup retained its writer lease"
    );
    server.close().await;
}

struct Held {
    entered: Notify,
    release: Semaphore,
}

#[async_trait]
impl Tool for Held {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        self.entered.notify_one();
        self.release.acquire().await.unwrap().forget();
        ToolOut::ok("released")
    }
}

#[tokio::test]
async fn closing_concurrent_conversation_owners_settles_the_root_before_endpoint_teardown() {
    let held = Arc::new(Held {
        entered: Notify::new(),
        release: Semaphore::new(0),
    });
    let (_temp, server, closed) = fixture_using(
        json!([
            {"text":"partial before close", "calls":[{"id":"held","name":"held","args":"{}"}]},
            {"text":"should not run"}
        ]),
        false,
        Some((
            held.clone(),
            ToolDef {
                name: "held".into(),
                description: "held inline".into(),
                parameters: json!({"type":"object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
            },
        )),
    );
    let id = create(&server).await;
    let conversation = server.hub.live(&id).unwrap();
    let directory =
        crate::session_messaging::Directory::new(server.options.directory.clone()).unwrap();
    let client = directory.external();
    let receipt = client
        .send(
            &server.path(&id).unwrap().display().to_string(),
            "question",
            true,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), held.entered.notified())
        .await
        .unwrap();
    let waiting = client.clone();
    let request_id = receipt.request_id.clone();
    let waiter = tokio::spawn(async move { waiting.wait(&request_id).await });
    tokio::task::yield_now().await;
    tokio::join!(conversation.close(), conversation.close());
    let outcome = tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Stopped, "{outcome:?}");
    assert!(outcome.text.contains("partial before close"), "{outcome:?}");
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    assert!(directory.owners().unwrap().is_empty());
    assert_eq!(client.wait(&receipt.request_id).await.unwrap(), outcome);
    server.close().await;
}

#[tokio::test]
async fn revoked_root_authority_removes_discovery_while_the_conversation_stays_hosted() {
    let (_temp, server, closed) = fixture(json!([]));
    let id = create(&server).await;
    let conversation = server.hub.live(&id).unwrap();
    let directory =
        crate::session_messaging::Directory::new(server.options.directory.clone()).unwrap();
    assert_eq!(directory.owners().unwrap().len(), 1);
    conversation.messaging_recipient().revoke();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !directory.owners().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(server.hub.live(&id).is_some());
    assert!(
        directory
            .external()
            .send(
                &server.path(&id).unwrap().display().to_string(),
                "offline",
                true
            )
            .await
            .is_err()
    );
    assert_eq!(closed.load(Ordering::SeqCst), 0);
    server.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}
