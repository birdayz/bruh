//! Real-agent producer contracts for metadata carried by the shared Watch seam.

use super::*;
use bruh_core::action::{Action, Outcome};
use bruh_core::context::ContextFiles;
use std::path::{Path, PathBuf};
use std::time::Instant;

async fn fresh_snapshot(client: &Client, id: &str) -> pb::Snapshot {
    let mut watch = client
        .watch(pb::WatchRequest {
            conversation_id: id.into(),
            ..Default::default()
        })
        .await
        .unwrap();
    next_snapshot(&mut watch).await
}

fn child_status<'a>(snapshot: &'a pb::Snapshot, name: &str) -> &'a pb::AgentStatus {
    snapshot
        .agents
        .iter()
        .find(|agent| agent.status.name == name)
        .unwrap()
        .status
        .as_option()
        .unwrap()
}

fn assert_running_child(status: &pb::AgentStatus, started: Instant, minimum_ms: u64) {
    assert_eq!(status.name, "metadata-child");
    assert_eq!(status.parent, bruh_agents::ROOT);
    assert_eq!(status.state, pb::AgentState::Running);
    assert_eq!(status.computer.as_deref(), Some("fixture-workstation"));
    assert_eq!(
        status.colour,
        Some(1),
        "the second child's real palette index"
    );
    assert_eq!(status.turns, Some(0));
    assert_eq!(status.turn_calls, Some(1));
    let elapsed = status.turn_elapsed_ms.expect("running child turn elapsed");
    assert!(
        elapsed >= minimum_ms,
        "producer lost elapsed time: {elapsed} < {minimum_ms}"
    );
    assert!(elapsed <= started.elapsed().as_millis() as u64);
    assert_eq!(status.activity.tool, "hold");
    assert_eq!(status.activity.args, "{}");
}

fn assert_completed_child(status: &pb::AgentStatus) {
    assert_eq!(status.name, "metadata-child");
    assert_eq!(status.state, pb::AgentState::Idle);
    assert_eq!(status.computer.as_deref(), Some("fixture-workstation"));
    assert_eq!(status.colour, Some(1));
    assert_eq!(status.turns, Some(1), "one actual child turn completed");
    assert_eq!(status.turn_calls, None);
    assert_eq!(status.turn_elapsed_ms, None);
    assert!(!status.activity.is_set());
    assert_eq!(
        status.last_reply.as_deref(),
        Some("child survived rejected guarded stop")
    );
}

#[tokio::test]
async fn real_child_metadata_is_published_while_held_and_after_completion_and_fresh_watch() {
    let (dir, server, factory) = fixture();
    factory.agents_enabled.store(true, Ordering::SeqCst);
    let hosted = Hosted::start(&server, &dir.path().join("run/child-metadata.sock"));
    let (id, mut watch, _) = opened(&hosted.client).await;
    let conversation = server.hub.live(&id).unwrap();
    let agents = conversation.agents().unwrap();
    let request = |name: &str| bruh_agents::Create {
        name: name.into(),
        provider: None,
        model: None,
        effort: None,
        cwd: dir.path().into(),
        computer: Some("fixture-workstation".into()),
        // The fixture's hold tool is target-independent. No controller I/O is
        // allowed to masquerade as a routed filesystem/process operation.
        tools: Some(vec!["hold".into()]),
    };
    let palette_zero = agents
        .create(bruh_agents::ROOT, request("palette-zero"))
        .await
        .unwrap();
    assert_eq!(palette_zero.colour, 0);
    let created = agents
        .create(bruh_agents::ROOT, request("metadata-child"))
        .await
        .unwrap();
    assert_eq!(created.colour, 1);
    assert_eq!(created.computer.as_deref(), Some("fixture-workstation"));
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            agent: "metadata-child".into(),
            text: "run one tool and then complete".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.started().await;
    let started = agents
        .entries()
        .into_iter()
        .find(|entry| entry.name == "metadata-child")
        .unwrap()
        .turn
        .unwrap()
        .0;
    let running = seen(&mut watch, |message| {
        status(message)
            .is_some_and(|status| status.name == "metadata-child" && status.activity.tool == "hold")
    })
    .await;
    assert_running_child(status(running.last().unwrap()).unwrap(), started, 0);

    // The barrier establishes the running lifecycle. This interval only makes
    // the elapsed-time observation distinguishable from a default zero.
    tokio::time::sleep(Duration::from_millis(25)).await;
    let minimum_ms = started.elapsed().as_millis() as u64;
    assert!(minimum_ms >= 25);
    agents
        .create(bruh_agents::ROOT, request("refresh-metadata"))
        .await
        .unwrap();
    let refreshed = seen(&mut watch, |message| {
        status(message).is_some_and(|status| {
            status.name == "metadata-child"
                && status.turn_elapsed_ms.is_some_and(|ms| ms >= minimum_ms)
        })
    })
    .await;
    assert_running_child(
        status(refreshed.last().unwrap()).unwrap(),
        started,
        minimum_ms,
    );
    let running_snapshot = fresh_snapshot(&hosted.client, &id).await;
    assert_running_child(
        child_status(&running_snapshot, "metadata-child"),
        started,
        minimum_ms,
    );
    assert_eq!(
        factory.held.release.available_permits(),
        0,
        "the child is demonstrably still held"
    );
    assert!(
        running_snapshot.running_turn.is_none(),
        "only the child is running"
    );

    factory.held.release.add_permits(1);
    let completed = seen(&mut watch, |message| {
        status(message).is_some_and(|status| {
            status.name == "metadata-child"
                && status.state == pb::AgentState::Idle
                && status.last_reply.is_some()
        })
    })
    .await;
    assert_completed_child(status(completed.last().unwrap()).unwrap());
    let completed_snapshot = fresh_snapshot(&hosted.client, &id).await;
    assert_completed_child(child_status(&completed_snapshot, "metadata-child"));
    hosted.finish(&server).await;
}

struct ContextFactory {
    inner: Arc<Fixture>,
    home: PathBuf,
}

#[async_trait::async_trait]
impl crate::Factory for ContextFactory {
    async fn create(&self, cwd: PathBuf) -> anyhow::Result<crate::SessionAgent> {
        let mut session = self.inner.create(cwd).await?;
        session.agent = session
            .agent
            .with_context_discovery(Some(self.home.clone()))?;
        Ok(session)
    }
    fn provider(&self, id: Option<&ProviderId>) -> anyhow::Result<Arc<dyn Provider>> {
        self.inner.provider(id)
    }
    fn providers(&self) -> Vec<crate::ProviderChoice> {
        self.inner.providers()
    }
}

fn context_server(directory: &Path, factory: Arc<ContextFactory>) -> Arc<Server> {
    let options = crate::Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        directory.into(),
        directory.join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    Server::new(
        factory,
        Arc::new(bruh_session_store::LocalStore::new(directory).unwrap()),
        options,
    )
}

fn context_paths(cwd: &Path, home: &Path) -> Vec<String> {
    ContextFiles::load(cwd, Some(home))
        .unwrap()
        .paths()
        .map(|path| path.display().to_string())
        .collect()
}

fn assert_root_metadata(
    snapshot: &pb::Snapshot,
    cwd: &Path,
    context_files: &[String],
    human_turns: u64,
) {
    assert_eq!(snapshot.agents[0].status.cwd, cwd.display().to_string());
    assert_eq!(snapshot.context_files, context_files);
    assert_eq!(snapshot.human_turns, Some(human_turns));
}

async fn completed_input(
    client: &Client,
    id: &str,
    watch: &mut crate::socket::WatchStream,
    runtime: bool,
    text: &str,
) {
    client
        .send(pb::SendRequest {
            conversation_id: id.into(),
            text: if runtime {
                ":input".into()
            } else {
                text.into()
            },
            command_only: runtime.then_some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let accepted = std::cell::Cell::new(false);
    let updates = seen(watch, |update| {
        if let Some(Update::Agent(agent)) = &update.update
            && let Some(pb::__buffa::oneof::agent_update::Change::Entry(entry)) = &agent.change
            && let Some(pb::__buffa::oneof::entry::Kind::Message(message)) = &entry.kind
            && message.role == pb::message::Role::User
            && message.text == if runtime { "plugin queued input" } else { text }
        {
            accepted.set(true);
        }
        // Idle actions also have completion news. A stale completion queued
        // after :cd must not stand in for this requested input's actual turn.
        accepted.get() && ended(update).is_some()
    })
    .await;
    let message = updates
        .iter()
        .find_map(|message| {
            let Some(Update::Agent(update)) = &message.update else {
                return None;
            };
            let Some(pb::__buffa::oneof::agent_update::Change::Entry(entry)) = &update.change
            else {
                return None;
            };
            let Some(pb::__buffa::oneof::entry::Kind::Message(message)) = &entry.kind else {
                return None;
            };
            (message.role == pb::message::Role::User
                && message.text == if runtime { "plugin queued input" } else { text })
            .then_some(message)
        })
        .unwrap_or_else(|| {
            panic!(
                "the hosted agent must accept input (runtime={runtime}, text={text:?}): {updates:?}"
            )
        });
    assert_eq!(
        message.origin.as_known(),
        Some(if runtime {
            pb::message::Origin::Runtime
        } else {
            pb::message::Origin::Unspecified
        })
    );
}

#[tokio::test]
async fn root_context_files_and_human_turns_are_produced_live_after_cd_and_after_cold_reopen() {
    let (dir, unused_server, inner) = fixture();
    unused_server.close().await;
    drop(unused_server);
    inner.script.lock().unwrap()["steps"] = json!([
        {"text":"first human completed"}, {"text":"runtime completed"},
        {"text":"second human completed"}, {"text":"second runtime completed"},
        {"text":"third human completed"}
    ]);
    let home = dir.path().join("fixture-home");
    std::fs::create_dir_all(home.join(".bruh")).unwrap();
    std::fs::write(home.join(".bruh/AGENTS.md"), "global metadata instructions").unwrap();
    let project_a = dir.path().join("workspace/project-a");
    let project_b = dir.path().join("workspace/project-b");
    std::fs::create_dir_all(&project_a).unwrap();
    std::fs::create_dir_all(&project_b).unwrap();
    std::fs::write(
        dir.path().join("workspace/AGENTS.md"),
        "common workspace instructions",
    )
    .unwrap();
    std::fs::write(project_a.join("AGENTS.md"), "project A instructions").unwrap();
    std::fs::write(project_b.join("AGENTS.md"), "project B instructions").unwrap();
    let paths_a = context_paths(&project_a, &home);
    let paths_b = context_paths(&project_b, &home);
    assert!(paths_a.contains(&project_a.join("AGENTS.md").display().to_string()));
    assert!(paths_b.contains(&project_b.join("AGENTS.md").display().to_string()));
    assert_ne!(paths_a, paths_b);
    let factory = Arc::new(ContextFactory {
        inner: inner.clone(),
        home,
    });
    let server = context_server(dir.path(), factory.clone());
    let hosted = Hosted::start(&server, &dir.path().join("run/root-metadata.sock"));
    let id = hosted
        .client
        .create_conversation(pb::CreateConversationRequest {
            cwd: project_a.display().to_string(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .id;
    let mut watch = hosted
        .client
        .watch(pb::WatchRequest {
            conversation_id: id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let initial = next_snapshot(&mut watch).await;
    assert_root_metadata(&initial, &project_a, &paths_a, 0);
    let journal = PathBuf::from(initial.session_path.unwrap());
    assert_eq!(inner.builds.load(Ordering::SeqCst), 1);

    completed_input(
        &hosted.client,
        &id,
        &mut watch,
        false,
        "first real human input",
    )
    .await;
    assert_root_metadata(
        &fresh_snapshot(&hosted.client, &id).await,
        &project_a,
        &paths_a,
        1,
    );
    completed_input(&hosted.client, &id, &mut watch, true, "").await;
    assert_root_metadata(
        &fresh_snapshot(&hosted.client, &id).await,
        &project_a,
        &paths_a,
        1,
    );
    completed_input(
        &hosted.client,
        &id,
        &mut watch,
        false,
        "second real human input",
    )
    .await;
    assert_root_metadata(
        &fresh_snapshot(&hosted.client, &id).await,
        &project_a,
        &paths_a,
        2,
    );
    let moved = action(
        &hosted.client,
        &id,
        None,
        Action::ChangeDirectory(project_b.clone()),
    )
    .await
    .unwrap();
    let updates = seen(&mut watch, |message| {
        finished(message).is_some_and(|finished| finished.action.id == moved)
    })
    .await;
    let outcome =
        crate::proto_conv::action_finished_from_proto(finished(updates.last().unwrap()).unwrap())
            .unwrap();
    assert!(
        matches!(outcome, bruh_core::Event::ActionFinished { result: Ok(Outcome::Directory(directory)), .. } if directory.cwd == project_b && directory.context_files.iter().map(|path| path.display().to_string()).collect::<Vec<_>>() == paths_b)
    );
    assert_root_metadata(
        &fresh_snapshot(&hosted.client, &id).await,
        &project_b,
        &paths_b,
        2,
    );
    completed_input(&hosted.client, &id, &mut watch, true, "").await;
    assert_root_metadata(
        &fresh_snapshot(&hosted.client, &id).await,
        &project_b,
        &paths_b,
        2,
    );
    completed_input(
        &hosted.client,
        &id,
        &mut watch,
        false,
        "third real human input",
    )
    .await;
    assert_root_metadata(
        &fresh_snapshot(&hosted.client, &id).await,
        &project_b,
        &paths_b,
        3,
    );
    assert!(journal.exists());
    drop(watch);
    hosted.finish(&server).await;
    drop(server);

    // :cd is deliberately not journalled (context spec): cold resume reloads
    // project A, while the full durable human count excludes both runtime items.
    let rebuilt = context_server(dir.path(), factory);
    let reopened = Hosted::start(&rebuilt, &dir.path().join("run/root-metadata.sock"));
    let result = reopened
        .client
        .create_conversation(pb::CreateConversationRequest {
            path: Some(journal.display().to_string()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned();
    assert_eq!(result.id, id);
    assert_eq!(
        inner.builds.load(Ordering::SeqCst),
        2,
        "this must be a cold reconstruction, not an existing hub handle"
    );
    let mut watch = reopened
        .client
        .watch(pb::WatchRequest {
            conversation_id: id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let cold = next_snapshot(&mut watch).await;
    assert_root_metadata(&cold, &project_a, &paths_a, 3);
    completed_input(&reopened.client, &id, &mut watch, true, "").await;
    assert_root_metadata(
        &fresh_snapshot(&reopened.client, &id).await,
        &project_a,
        &paths_a,
        3,
    );
    completed_input(
        &reopened.client,
        &id,
        &mut watch,
        false,
        "fourth real human after reopening",
    )
    .await;
    assert_root_metadata(
        &fresh_snapshot(&reopened.client, &id).await,
        &project_a,
        &paths_a,
        4,
    );
    reopened.finish(&rebuilt).await;
}
