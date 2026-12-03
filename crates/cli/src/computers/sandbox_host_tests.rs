//! Offline controller contracts: no sandbox host, Btrfs, Unix peer impersonation or root.
use super::*;
use bruh_compute::{Instance, LifecycleCapabilities, MutationContext, Operation, Provider};
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

const TARGET: &str = "00000000-0000-4000-8000-000000000001";
const CHECKPOINT: &str = "00000000-0000-4000-8000-000000000002";
const HOST: &str = "00000000-0000-4000-8000-000000000003";

fn requested() -> bruh_computers::ConfiguredProvider {
    serde_json::from_value(json!({"sandbox_host":{
        "endpoint":"unix:///tmp/offline-sandbox-host.sock", "image":"example.invalid/bruh:dev",
    }}))
    .unwrap()
}
fn frozen() -> bruh_computers::ConfiguredProvider {
    serde_json::from_value(json!({"sandbox_host":{
        "endpoint":"unix:///tmp/offline-sandbox-host.sock", "image":format!("example.invalid/bruh@sha256:{}", "a".repeat(64)),
        "host_id":HOST, "reserved":true,
    }})).unwrap()
}
pub(super) fn tool(dir: &Path) -> ComputeTool {
    let registry = bruh_core::Registry::new();
    let catalog =
        bruh_computers::Catalog::new(&bruh_core::tools::builtin(), &registry, dir.into(), true)
            .unwrap();
    ComputeTool {
        catalog,
        path: dir.join("config.yaml"),
        mounts: Default::default(),
        ports: Default::default(),
    }
}
#[tokio::test]
async fn runtime_inventory_is_passive_unknown_on_failure_and_overrides_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let mut template = requested();
    let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } = &mut template else {
        panic!()
    };
    sandbox_host.endpoint = dir.path().join("absent.sock").display().to_string();
    bruh_config::save_computer_provider(&tool.path, "test", &template).unwrap();
    let providers = tool.execute(json!({"action":"providers"})).await.unwrap();
    assert!(providers["providers"]["test"]["runtimes"].is_null());
    assert!(providers["providers"]["test"]["runtime_error"].is_string());
    assert!(providers["providers"]["test"]["resource_requests"].is_null());
    assert!(providers["providers"]["test"]["resource_pool"].is_null());
    assert!(providers["providers"]["test"]["disk_size"].is_null());
    let listed = tool.execute(json!({"action":"list"})).await.unwrap();
    assert!(listed["runtime_offers"]["test"]["runtimes"].is_null());
    assert!(listed["runtime_offers"]["test"]["error"].is_string());
    assert!(listed["runtime_offers"]["test"]["resource_requests"].is_null());
    assert!(listed["runtime_offers"]["test"]["resource_pool"].is_null());
    assert!(listed["runtime_offers"]["test"]["disk_size"].is_null());
    assert!(
        tool.execute(json!({"action":"list","runtime":"firecracker"}))
            .await
            .is_err()
    );
    assert!(
        tool.execute(
            json!({"action":"create","computer":"dev","provider":"test","runtime":"unknown"})
        )
        .await
        .is_err()
    );
    let docker: bruh_computers::ConfiguredProvider =
        serde_json::from_value(json!({"docker":{"context":"offline","image":"image"}})).unwrap();
    bruh_config::save_computer_provider(&tool.path, "docker", &docker).unwrap();
    let error = tool
        .execute(
            json!({"action":"create","computer":"dev","provider":"docker","runtime":"firecracker"}),
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("runtime overrides are only supported by sandbox_host"));
    for field in ["cpu_request_millis", "memory_request_bytes"] {
        assert!(
            tool.execute(json!({"action":"list",(field):1}))
                .await
                .is_err()
        );
        let error = tool
            .execute(json!({"action":"create","computer":"dev","provider":"docker",(field):1}))
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("resource requests are only supported by sandbox_host")
        );
    }
    assert!(
        tool.execute(json!({"action":"list","disk_bytes":137438953472u64}))
            .await
            .is_err()
    );
    let error = tool.execute(json!({"action":"create","computer":"dev","provider":"docker","disk_bytes":137438953472u64})).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("disk_bytes is only supported by sandbox_host firecracker")
    );
    assert!(
        !bruh_config::load_sandboxes(&tool.path)
            .unwrap()
            .contains_key("dev")
    );
}

#[tokio::test]
async fn pending_creation_retries_compare_prepared_resources_not_the_current_template() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let mut original = requested();
    let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } = &mut original else {
        unreachable!()
    };
    sandbox_host.endpoint = dir.path().join("absent.sock").display().to_string();
    sandbox_host.runtime = bruh_compute_sandbox::Runtime::Firecracker;
    let mut prepared = original.clone();
    let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } = &mut prepared else {
        unreachable!()
    };
    sandbox_host.reserved = true;
    sandbox_host.effective_resources = Some(bruh_compute_sandbox::Resources {
        cpu_millis: 4000,
        memory_bytes: 4294967296,
        pids_limit: 4096,
        cpu_request_millis: 500,
        memory_request_bytes: 1073741824,
        disk_bytes: Some(137438953472),
    });
    let mut current_template = original.clone();
    let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } = &mut current_template
    else {
        unreachable!()
    };
    sandbox_host.cpu_millis = Some(2000);
    sandbox_host.cpu_request_millis = Some(1000);
    bruh_config::save_computer_provider(&tool.path, "test", &current_template).unwrap();
    let mut journal = ComputeJournal::default();
    journal.creations.insert(
        "dev".into(),
        CreationIntent {
            provider: "test".into(),
            request_id: TARGET.into(),
            requested: original.clone(),
            prepared: Some(prepared.clone()),
        },
    );
    save_journal(&tool.path, &journal).unwrap();
    let error = tool
        .execute(json!({"action":"create","computer":"dev","provider":"test",
        "cpu_millis":2000,"cpu_request_millis":1000}))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("resource overrides conflict"));
    let error = tool
        .execute(json!({"action":"create","computer":"dev","provider":"test",
        "cpu_millis":4000,"cpu_request_millis":500}))
        .await
        .unwrap_err();
    assert!(
        !format!("{error:#}").contains("resource overrides conflict"),
        "effective values should pass retry compatibility: {error:#}"
    );
    let error = tool
        .execute(json!({"action":"create","computer":"dev","provider":"test",
        "disk_bytes":68719476736u64}))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("cannot resize"));
    let error = tool
        .execute(json!({"action":"create","computer":"dev","provider":"test",
        "disk_bytes":137438953472u64}))
        .await
        .unwrap_err();
    assert!(
        !format!("{error:#}").contains("cannot resize"),
        "frozen size should pass retry compatibility: {error:#}"
    );
    let retained = load_journal(&tool.path).unwrap();
    assert_eq!(retained.creations["dev"].requested, original);
    assert_eq!(retained.creations["dev"].prepared.as_ref(), Some(&prepared));
    assert_eq!(
        bruh_config::load(&tool.path).unwrap().computer_providers["test"],
        current_template
    );
    let metadata = serde_json::to_value(&prepared).unwrap()["sandbox_host"].clone();
    let error = tool
        .execute(json!({"action":"provider_add","provider":"metadata","sandbox_host":metadata}))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("effective_resources is observed reservation metadata"));
}

fn intent(action: &str, revision: u64) -> OperationIntent {
    OperationIntent {
        provider: "test".into(),
        definition: frozen(),
        action: action.into(),
        target: TARGET.into(),
        expected_revision: revision,
    }
}

#[derive(Clone, Copy)]
enum ReplyMode {
    Complete,
    LostReply,
    NeverReply,
    Reject,
}
struct AcceptedMutation {
    action: String,
    target: String,
    context: MutationContext,
    operation: Operation,
}
struct HostState {
    revision: u64,
    operations: BTreeMap<String, AcceptedMutation>,
}
struct FakeHost {
    path: PathBuf,
    mode: ReplyMode,
    submissions: AtomicUsize,
    lookups: AtomicUsize,
    accepted: tokio::sync::Notify,
    state: Mutex<HostState>,
}
impl FakeHost {
    fn new(path: PathBuf, mode: ReplyMode, revision: u64) -> Self {
        Self {
            path,
            mode,
            submissions: AtomicUsize::new(0),
            lookups: AtomicUsize::new(0),
            accepted: tokio::sync::Notify::new(),
            state: Mutex::new(HostState {
                revision,
                operations: BTreeMap::new(),
            }),
        }
    }
    async fn submit(
        &self,
        action: &str,
        target: &str,
        context: &MutationContext,
    ) -> Result<Operation> {
        // The host sees exactly the intent already durable on the controller.
        let journal = load_journal(&self.path).unwrap();
        let saved = &journal.operations[&context.operation_id];
        assert_eq!(saved.action, action);
        assert_eq!(saved.target, target);
        assert_eq!(Some(saved.expected_revision), context.expected_revision);
        self.accept(action, target, context).await
    }
    /// Remote authority, independent of the controller's journal. None omits the
    /// CAS guard but remains part of the immutable deduplication identity.
    async fn accept(
        &self,
        action: &str,
        target: &str,
        context: &MutationContext,
    ) -> Result<Operation> {
        self.submissions.fetch_add(1, Ordering::SeqCst);
        let operation = {
            let mut state = self.state.lock().unwrap();
            if let Some(saved) = state.operations.get(&context.operation_id) {
                if saved.action != action || saved.target != target || saved.context != *context {
                    anyhow::bail!("remote operation ID belongs to a different frozen intent");
                }
                // Match the original CAS before considering the current revision.
                return Ok(saved.operation.clone());
            }
            if matches!(self.mode, ReplyMode::Reject) {
                anyhow::bail!("request rejected before acceptance");
            }
            if context
                .expected_revision
                .is_some_and(|revision| revision != state.revision)
            {
                anyhow::bail!("current revision does not match expected revision");
            }
            state.revision += 1;
            let operation = Operation {
                id: context.operation_id.clone(),
                state: "completed".into(),
                result: Some(json!({"target":target,"revision":state.revision})),
                error: None,
            };
            state.operations.insert(
                operation.id.clone(),
                AcceptedMutation {
                    action: action.into(),
                    target: target.into(),
                    context: context.clone(),
                    operation: operation.clone(),
                },
            );
            operation
        };
        self.accepted.notify_one();
        match self.mode {
            ReplyMode::LostReply => anyhow::bail!("reply lost after acceptance"),
            ReplyMode::NeverReply => std::future::pending().await,
            _ => Ok(operation),
        }
    }
}
#[async_trait::async_trait]
impl Provider for FakeHost {
    fn lifecycle_capabilities(&self) -> LifecycleCapabilities {
        LifecycleCapabilities {
            pause: true,
            start: true,
            suspend_filesystem: true,
            operations: true,
            ..Default::default()
        }
    }
    async fn operation(&self, id: &str) -> Result<Option<Operation>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .state
            .lock()
            .unwrap()
            .operations
            .get(id)
            .map(|saved| saved.operation.clone()))
    }
    async fn pause(&self, target: &str, context: &MutationContext) -> Result<Operation> {
        self.submit("pause", target, context).await
    }
    async fn start(&self, target: &str, context: &MutationContext) -> Result<Operation> {
        self.submit("start", target, context).await
    }
    async fn suspend_filesystem(
        &self,
        target: &str,
        context: &MutationContext,
    ) -> Result<Operation> {
        self.submit("suspend_filesystem", target, context).await
    }
    async fn list(&self) -> Result<Vec<Instance>> {
        Ok(vec![])
    }
    async fn inspect(&self, _: &str) -> Result<Option<Instance>> {
        Ok(None)
    }
    async fn create(&self, _: &str) -> Result<Instance> {
        anyhow::bail!("unexpected legacy create")
    }
    async fn delete(&self, _: &str) -> Result<()> {
        anyhow::bail!("unexpected delete")
    }
    async fn connect(&self, _: &str) -> Result<Arc<dyn bruh_core::computer::Computer>> {
        anyhow::bail!("unexpected connect")
    }
}

#[tokio::test]
async fn lifecycle_retry_resubmits_exact_frozen_intent_without_repeating_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let host = FakeHost::new(tool.path.clone(), ReplyMode::Complete, 7);
    let first = tool
        .lifecycle_mutation_on(intent("pause", 7), None, &host)
        .await
        .unwrap();
    let operation_id = first["operation_id"].as_str().unwrap();
    uuid::Uuid::parse_str(operation_id).unwrap();
    assert_eq!(first["operation"]["result"]["revision"], 8);
    assert_eq!(first["recovered"], false);
    let next = tool
        .lifecycle_mutation_on(intent("start", 8), None, &host)
        .await
        .unwrap();
    assert_eq!(next["operation"]["result"]["revision"], 9);
    let recovered = tool
        .lifecycle_mutation_on(intent("pause", 7), None, &host)
        .await
        .unwrap();
    assert_eq!(recovered["operation_id"], operation_id);
    assert_eq!(recovered["operation"]["result"]["revision"], 8);
    assert_eq!(recovered["recovered"], false);
    assert_eq!(host.submissions.load(Ordering::SeqCst), 3);
    assert_eq!(host.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(host.state.lock().unwrap().revision, 9);
    assert_eq!(host.state.lock().unwrap().operations.len(), 2);
    assert!(
        tool.lifecycle_mutation_on(intent("start", 9), Some(operation_id.into()), &host)
            .await
            .is_err()
    );
    assert_eq!(host.submissions.load(Ordering::SeqCst), 3);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(journal_path(&tool.path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[tokio::test]
async fn remote_same_id_conflicts_are_rejected_with_new_and_preexisting_journals() {
    for preexisting in [false, true] {
        for (action, target, revision) in [
            ("pause", TARGET, Some(6)),
            ("pause", TARGET, None),
            ("start", TARGET, Some(7)),
            ("pause", HOST, Some(7)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let tool = tool(dir.path());
            let host = FakeHost::new(
                tool.path.clone(),
                ReplyMode::Complete,
                revision.unwrap_or(7),
            );
            let remote_context = MutationContext {
                operation_id: CHECKPOINT.into(),
                expected_revision: revision,
            };
            let remote = host.accept(action, target, &remote_context).await.unwrap();
            let current_revision = host.state.lock().unwrap().revision;
            // The remote intent predates this controller. A local journal entry
            // for the forged intent proves nothing about ownership of the ID.
            if preexisting {
                let mut journal = ComputeJournal::default();
                journal
                    .operations
                    .insert(CHECKPOINT.into(), intent("pause", 7));
                save_journal(&tool.path, &journal).unwrap();
            }
            let error = tool
                .lifecycle_mutation_on(intent("pause", 7), Some(CHECKPOINT.into()), &host)
                .await
                .unwrap_err();
            let error = format!("{error:#}");
            assert!(
                error.contains("remote operation ID belongs to a different frozen intent"),
                "{error}"
            );
            assert!(error.contains(CHECKPOINT), "{error}");
            assert!(error.contains("do not assume rollback"), "{error}");
            assert_eq!(
                load_journal(&tool.path).unwrap().operations[CHECKPOINT],
                intent("pause", 7)
            );
            assert_eq!(host.submissions.load(Ordering::SeqCst), 2);
            assert_eq!(host.lookups.load(Ordering::SeqCst), 0);
            let state = host.state.lock().unwrap();
            assert_eq!(state.revision, current_revision);
            assert_eq!(state.operations.len(), 1);
            assert_eq!(state.operations[CHECKPOINT].context, remote_context);
            assert_eq!(state.operations[CHECKPOINT].operation, remote);
        }
    }
}

#[tokio::test]
async fn canceled_blocking_writer_keeps_the_lifecycle_lease_until_its_rename_settles() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let lease = tool.lifecycle_lock().await.unwrap();
    let published = dir.path().join("published");
    let output = published.clone();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let waiting = tokio::spawn(async move {
        lifecycle_writer(&lease, move || {
            started.send(()).unwrap();
            released.recv().unwrap();
            std::fs::write(output, "published after cancellation")?;
            Ok(())
        })
        .await
    });
    ready.await.unwrap();
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    let still_locked =
        tokio::time::timeout(std::time::Duration::from_millis(40), tool.lifecycle_lock())
            .await
            .is_err();
    release.send(()).unwrap();
    assert!(
        still_locked,
        "another action observed config before the detached writer settled"
    );
    tokio::time::timeout(std::time::Duration::from_secs(3), tool.lifecycle_lock())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(published).unwrap(),
        "published after cancellation"
    );
}

#[tokio::test]
async fn corrupt_journal_is_not_reset_or_submitted_to_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let host = FakeHost::new(tool.path.clone(), ReplyMode::Complete, 7);
    let corrupt = "{partially damaged journal";
    std::fs::write(journal_path(&tool.path), corrupt).unwrap();
    assert!(
        tool.lifecycle_mutation_on(intent("pause", 7), None, &host)
            .await
            .is_err()
    );
    assert_eq!(host.submissions.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_to_string(journal_path(&tool.path)).unwrap(),
        corrupt
    );
}

#[tokio::test]
async fn lost_reply_retains_uncertainty_then_exact_replay_returns_history_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let host = FakeHost::new(tool.path.clone(), ReplyMode::LostReply, 3);
    let error = tool
        .lifecycle_mutation_on(intent("suspend_filesystem", 3), None, &host)
        .await
        .unwrap_err();
    let journal = load_journal(&tool.path).unwrap();
    let (id, saved) = journal.operations.iter().next().unwrap();
    assert_eq!(saved, &intent("suspend_filesystem", 3));
    let error = format!("{error:#}");
    assert!(error.contains(id), "{error}");
    assert!(error.contains("reply lost after acceptance"), "{error}");
    assert!(error.contains("do not assume rollback"), "{error}");
    assert!(
        error.contains("retry the exact original action, target and expected_revision"),
        "{error}"
    );
    assert_eq!(host.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(host.submissions.load(Ordering::SeqCst), 1);
    assert_eq!(host.state.lock().unwrap().revision, 4);

    let result = tool
        .lifecycle_mutation_on(intent("suspend_filesystem", 3), Some(id.clone()), &host)
        .await
        .unwrap();
    assert_eq!(result["operation_id"], id.as_str());
    assert_eq!(result["operation"]["state"], "completed");
    assert_eq!(result["operation"]["result"]["revision"], 4);
    assert_eq!(result["recovered"], false);
    assert_eq!(host.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(host.submissions.load(Ordering::SeqCst), 2);
    assert_eq!(host.state.lock().unwrap().revision, 4);
    assert_eq!(load_journal(&tool.path).unwrap().operations[id], *saved);
}

#[tokio::test(start_paused = true)]
async fn timeout_retains_the_exact_intent_without_substituting_a_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let host = FakeHost::new(tool.path.clone(), ReplyMode::NeverReply, 3);
    let error = tool
        .lifecycle_mutation_on(intent("pause", 3), None, &host)
        .await
        .unwrap_err();
    let journal = load_journal(&tool.path).unwrap();
    let (id, saved) = journal.operations.iter().next().unwrap();
    assert_eq!(saved, &intent("pause", 3));
    let error = format!("{error:#}");
    assert!(error.contains(id), "{error}");
    assert!(error.contains("lifecycle submission timed out"), "{error}");
    assert!(error.contains("do not assume rollback"), "{error}");
    assert_eq!(host.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(host.submissions.load(Ordering::SeqCst), 1);
    assert_eq!(host.state.lock().unwrap().revision, 4);

    let result = tool
        .lifecycle_mutation_on(intent("pause", 3), Some(id.clone()), &host)
        .await
        .unwrap();
    assert_eq!(result["operation_id"], id.as_str());
    assert_eq!(result["operation"]["result"]["revision"], 4);
    assert_eq!(result["recovered"], false);
    assert_eq!(host.submissions.load(Ordering::SeqCst), 2);
    assert_eq!(host.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(host.state.lock().unwrap().revision, 4);
}

#[tokio::test]
async fn cancelled_wait_keeps_the_operation_and_retry_resubmits_the_frozen_intent() {
    let dir = tempfile::tempdir().unwrap();
    let tool = Arc::new(tool(dir.path()));
    let host = Arc::new(FakeHost::new(tool.path.clone(), ReplyMode::NeverReply, 3));
    let waiting = {
        let tool = tool.clone();
        let host = host.clone();
        tokio::spawn(async move {
            tool.lifecycle_mutation_on(intent("pause", 3), None, host.as_ref())
                .await
        })
    };
    host.accepted.notified().await;
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    let journal = load_journal(&tool.path).unwrap();
    assert_eq!(journal.operations.len(), 1);
    let recovered = tool
        .lifecycle_mutation_on(intent("pause", 3), None, host.as_ref())
        .await
        .unwrap();
    assert_eq!(
        recovered["operation_id"],
        journal.operations.keys().next().unwrap().as_str()
    );
    assert_eq!(recovered["operation"]["result"]["revision"], 4);
    assert_eq!(recovered["recovered"], false);
    assert_eq!(host.submissions.load(Ordering::SeqCst), 2);
    assert_eq!(host.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(host.state.lock().unwrap().revision, 4);
}

#[tokio::test]
async fn uncertain_error_exposes_the_uuid_and_keeps_the_exact_intent() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let host = FakeHost::new(tool.path.clone(), ReplyMode::Reject, 7);
    let error = tool
        .lifecycle_mutation_on(intent("pause", 7), None, &host)
        .await
        .unwrap_err();
    let journal = load_journal(&tool.path).unwrap();
    let (id, saved) = journal.operations.iter().next().unwrap();
    assert_eq!(saved, &intent("pause", 7));
    assert!(format!("{error:#}").contains(id));
    assert!(format!("{error:#}").contains("do not assume rollback"));
    assert!(format!("{error:#}").contains("request rejected before acceptance"));
    assert_eq!(host.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(host.submissions.load(Ordering::SeqCst), 1);
    assert_eq!(host.state.lock().unwrap().revision, 7);
}

#[tokio::test]
async fn preparation_journals_the_sandbox_id_before_host_pins_and_config_save() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    bruh_config::save_computer_provider(&tool.path, "test", &requested()).unwrap();
    let path = tool.path.clone();
    let saved = tool
        .reserve_prepared_creation_with(
            "dev",
            "test",
            requested(),
            move |spec, provider, request_id, computer| async move {
                assert_eq!(spec, requested());
                assert_eq!(provider, "test");
                assert_eq!(computer, "dev");
                let journal = load_journal(&path).unwrap();
                let intent = &journal.creations["dev"];
                // The journaled UUID is the host's sandbox ID: the idempotency
                // key for reserve, create and delete.
                assert_eq!(intent.request_id, request_id);
                assert!(uuid::Uuid::parse_str(&request_id).is_ok());
                assert!(bruh_config::load_sandboxes(&path).unwrap().is_empty());
                Ok(frozen())
            },
        )
        .await
        .unwrap();
    assert_eq!(saved.config, frozen());
    let journal = load_journal(&tool.path).unwrap();
    assert_eq!(journal.creations["dev"].request_id, saved.request_id);
    assert_eq!(journal.creations["dev"].prepared.as_ref(), Some(&frozen()));
    // Includes the visible-save/lost-ack case: exact config exists, and the
    // durable journal resolves the original identity without another prepare.
    let retry = tool
        .reserve_prepared_creation_with("dev", "test", requested(), |_, _, _, _| async {
            panic!("a frozen reservation must not be prepared again")
        })
        .await
        .unwrap();
    assert_eq!(retry, saved);
    let mut conflicting = requested();
    let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } = &mut conflicting else {
        unreachable!()
    };
    sandbox_host.image = "different:tag".into();
    let mut networked = requested();
    let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } = &mut networked else {
        unreachable!()
    };
    // A retry cannot change the network either: it is part of the frozen spec.
    sandbox_host.network = bruh_compute_sandbox::Network::Full;
    for conflicting in [conflicting, networked] {
        assert!(
            tool.reserve_prepared_creation_with("dev", "test", conflicting, |_, _, _, _| async {
                panic!("conflicting intent reached host")
            })
            .await
            .is_err()
        );
    }
    assert_eq!(
        bruh_config::load_sandboxes(&tool.path).unwrap().get("dev"),
        Some(&saved)
    );
}

#[tokio::test]
async fn config_save_failure_retains_host_pin_and_recovers_the_same_target() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let path = tool.path.clone();
    let error = tool
        .reserve_prepared_creation_with("dev", "test", requested(), move |_, _, _, _| async move {
            // Cause the later config writer to fail, after the host pin was obtained.
            std::fs::create_dir(&path).unwrap();
            Ok(frozen())
        })
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("host reservation retained"));
    let journal = load_journal(&tool.path).unwrap();
    let target = journal.creations["dev"].request_id.clone();
    assert_eq!(journal.creations["dev"].prepared.as_ref(), Some(&frozen()));
    std::fs::remove_dir(&tool.path).unwrap();
    let saved = tool
        .reserve_prepared_creation_with("dev", "test", requested(), |_, _, _, _| async {
            panic!("config-save error must not abandon or replace a prepared pin")
        })
        .await
        .unwrap();
    assert_eq!(saved.request_id, target);
    assert_eq!(saved.config, frozen());
}

#[tokio::test]
async fn cancellation_during_prepare_retains_the_journaled_target_for_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let tool = Arc::new(tool(dir.path()));
    let preparing = Arc::new(tokio::sync::Notify::new());
    let waiting = {
        let tool = tool.clone();
        let preparing = preparing.clone();
        tokio::spawn(async move {
            tool.reserve_prepared_creation_with(
                "dev",
                "test",
                requested(),
                move |_, _, _, _| async move {
                    preparing.notify_one();
                    std::future::pending().await
                },
            )
            .await
        })
    };
    preparing.notified().await;
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    let journal = load_journal(&tool.path).unwrap();
    let target = journal.creations["dev"].request_id.clone();
    assert!(journal.creations["dev"].prepared.is_none());
    let expected = target.clone();
    let saved = tool
        .reserve_prepared_creation_with(
            "dev",
            "test",
            requested(),
            move |_, _, request_id, computer| async move {
                assert_eq!(computer, "dev");
                assert_eq!(request_id, expected);
                Ok(frozen())
            },
        )
        .await
        .unwrap();
    assert_eq!(saved.request_id, target);
}

#[tokio::test]
async fn discovery_and_guards_are_constant_schema_and_never_use_docker_or_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    bruh_config::save_computer_provider(&tool.path, "test", &requested()).unwrap();
    let schema = tool.definition().parameters;
    for action in [
        "pause",
        "start",
        "suspend_filesystem",
        "archive",
        "evict",
        "hydrate",
        "inspect_snapshot",
        "operation",
    ] {
        assert!(
            schema["properties"]["action"]["enum"]
                .as_array()
                .unwrap()
                .contains(&json!(action))
        );
    }
    let discovery = tool.execute(json!({"action":"providers"})).await.unwrap();
    assert_eq!(
        discovery["providers"]["test"]["lifecycle_capabilities"]["suspend_filesystem"],
        true
    );
    assert_eq!(
        discovery["providers"]["test"]["lifecycle_capabilities"]["suspend_memory"],
        false
    );
    assert_eq!(
        discovery["providers"]["test"]["lifecycle_capabilities"]["archive"],
        false
    );
    let sandbox_host = serde_json::to_value(requested()).unwrap()["sandbox_host"].clone();
    for args in [
        json!({"action":"provider_add","provider":"test","sandbox_host":sandbox_host,"context":"mixed"}),
        json!({"action":"provider_add","provider":"test","sandbox_host":sandbox_host,"substrate":{}}),
        json!({"action":"provider_add","provider":"test","sandbox_host":sandbox_host,"filesystem":{"type":"image"}}),
        json!({"action":"list","sandbox_host":sandbox_host}),
        json!({"action":"create","computer":"dev","provider":"test","filesystem":{"type":"image"}}),
        json!({"action":"create","computer":"dev","provider":"test","cpu_millis":0}),
        json!({"action":"pause","computer":"dev"}),
        json!({"action":"start","computer":"dev","expected_revision":1,"operation_id":"not-a-uuid"}),
        json!({"action":"list","expected_revision":1}),
        json!({"action":"list","operation_id":TARGET}),
        json!({"action":"operation"}),
        json!({"action":"inspect_snapshot","provider":"test"}),
        json!({"action":"archive","provider":"test","checkpoint":CHECKPOINT}),
        json!({"action":"archive","provider":"test","computer":"dev","checkpoint":CHECKPOINT,"expected_revision":1}),
        json!({"action":"archive","provider":"test","checkpoint":CHECKPOINT,"expected_revision":1}),
    ] {
        assert!(tool.execute(args.clone()).await.is_err(), "{args}");
    }
    assert!(load_journal(&tool.path).unwrap().creations.is_empty());
    assert!(load_journal(&tool.path).unwrap().operations.is_empty());
    let spec = requested()
        .with_create_options("test", None, Some(CHECKPOINT.into()))
        .unwrap();
    bruh_config::reserve_sandbox_with_spec_and_id(&tool.path, "dev", "test", Some(spec), TARGET)
        .unwrap();
    for args in [
        json!({"action":"mount","computer":"dev","mountpoint":dir.path().join("mount")}),
        json!({"action":"forward_port","computer":"dev","remote_port":8080}),
        json!({"action":"create","computer":"dev","provider":"other"}),
        json!({"action":"delete_snapshot","provider":"test","snapshot":CHECKPOINT}),
    ] {
        assert!(tool.execute(args).await.is_err());
    }
    assert_eq!(
        tool.execute(json!({"action":"provider_remove","provider":"test"}))
            .await
            .unwrap()["status"],
        "blocked"
    );
    assert_eq!(schema, tool.definition().parameters);
}

#[tokio::test]
async fn unsaved_creation_journal_also_blocks_provider_removal() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    bruh_config::save_computer_provider(&tool.path, "test", &requested()).unwrap();
    let mut journal = ComputeJournal::default();
    journal.creations.insert(
        "pending".into(),
        CreationIntent {
            provider: "test".into(),
            request_id: TARGET.into(),
            requested: requested(),
            prepared: None,
        },
    );
    save_journal(&tool.path, &journal).unwrap();
    let removed = tool
        .execute(json!({"action":"provider_remove","provider":"test"}))
        .await
        .unwrap();
    assert_eq!(removed["status"], "blocked");
    assert_eq!(removed["computers"], json!(["pending"]));
}

/// A journal written by the RFC 0025 build: runsc intents with phase operation
/// IDs next to another provider's lifecycle intent.
fn rfc_0025_journal() -> serde_json::Value {
    let runsc = json!({"runsc":{
        "endpoint":"unix:///run/bruh-runsc/control.sock", "image":"example.invalid/bruh:dev",
        "host_id":HOST, "reservation":"00000000-0000-4000-8000-000000000004",
    }});
    json!({
        "creations": {
            "old-runsc": {"provider":"runsc-dev", "request_id":TARGET,
                "prepare_operation_id":"00000000-0000-4000-8000-0000000000a1",
                "create_operation_id":"00000000-0000-4000-8000-0000000000a2",
                "requested":runsc, "prepared":runsc},
            "dev": {"provider":"test", "request_id":"00000000-0000-4000-8000-0000000000b1",
                "prepare_operation_id":"00000000-0000-4000-8000-0000000000b2",
                "create_operation_id":"00000000-0000-4000-8000-0000000000b3",
                "requested":serde_json::to_value(requested()).unwrap()},
        },
        "operations": {
            "00000000-0000-4000-8000-0000000000c1": {"provider":"runsc-dev", "definition":runsc,
                "action":"pause", "target":TARGET, "expected_revision":3},
            "00000000-0000-4000-8000-0000000000c2": {"provider":"docker", "definition":{"docker":{"context":"offline"}},
                "action":"pause", "target":"docker-target", "expected_revision":1},
        },
    })
}

#[tokio::test]
async fn rfc_0025_journals_still_load_and_never_block_other_providers() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let path = journal_path(&tool.path);
    std::fs::write(&path, serde_json::to_vec(&rfc_0025_journal()).unwrap()).unwrap();
    let journal = load_journal(&tool.path).unwrap();
    // Readable entries load, legacy phase IDs and all; runsc ones are set aside.
    assert_eq!(journal.creations.keys().collect::<Vec<_>>(), ["dev"]);
    assert_eq!(
        journal.operations.keys().collect::<Vec<_>>(),
        ["00000000-0000-4000-8000-0000000000c2"]
    );
    assert_eq!(journal.unreadable.creations.len(), 1);
    assert_eq!(journal.unreadable.operations.len(), 1);
    // Other providers' journal reads keep working.
    bruh_config::save_computer_provider(&tool.path, "other", &requested()).unwrap();
    let removed = tool
        .execute(json!({"action":"provider_remove","provider":"other"}))
        .await
        .unwrap();
    assert_eq!(removed["status"], "removed");
    let blocked = tool
        .execute(json!({"action":"provider_remove","provider":"test"}))
        .await
        .unwrap();
    assert_eq!(blocked["computers"], json!(["dev"]));
    // Saving writes the unreadable entries back verbatim and drops only the
    // retired phase IDs of readable ones.
    save_journal(&tool.path, &journal).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let old = rfc_0025_journal();
    assert_eq!(
        saved["creations"]["old-runsc"],
        old["creations"]["old-runsc"]
    );
    assert_eq!(
        saved["operations"]["00000000-0000-4000-8000-0000000000c1"],
        old["operations"]["00000000-0000-4000-8000-0000000000c1"]
    );
    assert!(
        saved["creations"]["dev"]
            .get("prepare_operation_id")
            .is_none()
    );
    assert_eq!(
        saved["creations"]["dev"]["request_id"],
        "00000000-0000-4000-8000-0000000000b1"
    );
    // A new readable entry under the same key replaces an unreadable one.
    let mut journal = load_journal(&tool.path).unwrap();
    let mut replacement = journal.creations["dev"].clone();
    replacement.request_id = "00000000-0000-4000-8000-0000000000d1".into();
    journal.creations.insert("old-runsc".into(), replacement);
    save_journal(&tool.path, &journal).unwrap();
    let journal = load_journal(&tool.path).unwrap();
    assert!(journal.unreadable.creations.is_empty());
    assert_eq!(
        journal.creations["old-runsc"].request_id,
        "00000000-0000-4000-8000-0000000000d1"
    );
    // A file that is not a journal at all names itself.
    std::fs::write(&path, b"{\"creations\": 7}").unwrap();
    let error = format!("{:#}", load_journal(&tool.path).err().unwrap());
    assert!(error.contains("compute-operations.json"), "{error}");
}

/// Records which lookups it was asked for.
#[derive(Default)]
struct Lookups(Mutex<Vec<&'static str>>);
#[async_trait::async_trait]
impl Provider for Lookups {
    async fn operation(&self, _: &str) -> Result<Option<Operation>> {
        self.0.lock().unwrap().push("operation");
        Ok(None)
    }
    async fn list(&self) -> Result<Vec<Instance>> {
        Ok(vec![])
    }
    async fn inspect(&self, id: &str) -> Result<Option<Instance>> {
        self.0.lock().unwrap().push("inspect");
        Ok(Some(Instance {
            id: id.into(),
            request_id: id.into(),
            state: "reserved".into(),
            workspace: "/workspace".into(),
            filesystem: json!(null),
        }))
    }
    async fn create(&self, _: &str) -> Result<Instance> {
        anyhow::bail!("unexpected create")
    }
    async fn delete(&self, _: &str) -> Result<()> {
        anyhow::bail!("unexpected delete")
    }
    async fn connect(&self, _: &str) -> Result<Arc<dyn bruh_core::computer::Computer>> {
        anyhow::bail!("unexpected connect")
    }
}

#[tokio::test]
async fn a_creation_id_lookup_reports_the_sandbox_not_a_missing_operation() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let mut journal = ComputeJournal::default();
    journal.creations.insert(
        "pending".into(),
        CreationIntent {
            provider: "test".into(),
            request_id: TARGET.into(),
            requested: requested(),
            prepared: None,
        },
    );
    journal
        .operations
        .insert(CHECKPOINT.into(), intent("pause", 1));
    save_journal(&tool.path, &journal).unwrap();
    let lookups = Arc::new(Lookups::default());
    let build = |definition: &bruh_computers::ConfiguredProvider, name: &str| {
        assert_eq!(name, "test");
        let expected = if definition == &requested() {
            "requested"
        } else {
            "frozen"
        };
        lookups.0.lock().unwrap().push(expected);
        Ok(lookups.clone() as Arc<dyn Provider>)
    };
    // The host never records a sandbox ID as an operation: the lookup
    // inspects the sandbox, through the definition the creation requested.
    let found = tool
        .operation_lookup(TARGET.into(), None, build)
        .await
        .unwrap();
    assert_eq!(*lookups.0.lock().unwrap(), ["requested", "inspect"]);
    assert_eq!(
        found["creation"],
        json!({"computer":"pending","request_id":TARGET,"prepared":false})
    );
    assert_eq!(
        (&found["instance"]["id"], &found["instance"]["state"]),
        (&json!(TARGET), &json!("reserved"))
    );
    assert!(found.get("operation").is_none(), "{found}");
    // A journaled operation is still the host's to report.
    lookups.0.lock().unwrap().clear();
    let found = tool
        .operation_lookup(CHECKPOINT.into(), None, build)
        .await
        .unwrap();
    assert_eq!(*lookups.0.lock().unwrap(), ["frozen", "operation"]);
    assert!(found.get("creation").is_none(), "{found}");
    // Named with another provider, the creation is refused.
    let error = tool
        .execute(json!({"action":"operation","operation_id":TARGET,"provider":"other"}))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "creation belongs to another provider");
}
