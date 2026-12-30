use super::*;
use bruh_core::diagnostics::{attach, diagnostic_error};
use bruh_core::tools::TasksTool;

const SECRET: &str = "PRIVATE_REMOTE_RESPONSE_BODY_741b";
const SUMMARY: &str = "remote connection failed";

fn failure() -> anyhow::Error {
    attach(
        anyhow::anyhow!("SDK body: {SECRET}"),
        SUMMARY,
        format!("Full connection response:\n{SECRET}"),
    )
    .context(format!("private outer context: {SECRET}"))
}

enum FailurePoint {
    Read,
    Directory,
    Write,
    Exec,
}
struct FailingComputer(FailurePoint);
#[async_trait]
impl Computer for FailingComputer {
    async fn read(&self, _: &Path) -> Result<Vec<u8>> {
        if matches!(self.0, FailurePoint::Read) {
            Err(failure())
        } else {
            Ok(b"original\n".to_vec())
        }
    }
    async fn write(&self, _: &Path, _: &[u8]) -> Result<()> {
        if matches!(self.0, FailurePoint::Write) {
            Err(failure())
        } else {
            Ok(())
        }
    }
    async fn create_dir_all(&self, _: &Path) -> Result<()> {
        if matches!(self.0, FailurePoint::Directory) {
            Err(failure())
        } else {
            Ok(())
        }
    }
    async fn exec(&self, _: ExecRequest) -> Result<ExecOutput> {
        Err(failure())
    }
}

#[tokio::test]
async fn remote_bash_rejects_a_service_without_running_it() {
    let ctx = ToolCtx {
        cwd: "/remote".into(),
    };
    let ToolOut::Done(out) = remote_bash(
        json!({ "command": "true", "background": true, "service": true }),
        &ctx,
        Arc::new(FailingComputer(FailurePoint::Exec)),
    )
    .await
    else {
        panic!("a remote service must not start");
    };
    assert!(out.is_error && out.text.contains("only supported on the local computer"));
}

#[tokio::test]
async fn remote_bash_failure_stays_model_safe_when_background_work_is_collected() {
    let ctx = ToolCtx {
        cwd: "/remote".into(),
    };
    let ToolOut::Deferred(work) = remote_bash(
        json!({ "command": "true", "background": true }),
        &ctx,
        Arc::new(FailingComputer(FailurePoint::Exec)),
    )
    .await
    else {
        panic!("background remote bash must be owned work")
    };
    let tasks = bruh_core::task::Tasks::new();
    let id = tasks.public_id(tasks.spawn("bash", "{}", work));
    let collected = run(
        Arc::new(TasksTool(tasks)),
        json!({ "action": "collect", "id": id }),
    )
    .await;
    assert!(collected.is_error);
    assert!(collected.text.contains(SUMMARY));
    assert!(!collected.text.contains(SECRET));
}

#[tokio::test]
async fn remote_file_failures_keep_path_prefixes_and_only_the_model_summary() {
    let ctx = ToolCtx {
        cwd: "/remote".into(),
    };
    for (name, args, point, path) in [
        (
            "read",
            json!({ "path": "target" }),
            FailurePoint::Read,
            "/remote/target",
        ),
        (
            "write",
            json!({ "path": "target", "content": "new" }),
            FailurePoint::Directory,
            "/remote",
        ),
        (
            "write",
            json!({ "path": "target", "content": "new" }),
            FailurePoint::Write,
            "/remote/target",
        ),
        (
            "edit",
            json!({ "path": "target", "old": "original", "new": "new" }),
            FailurePoint::Read,
            "/remote/target",
        ),
        (
            "edit",
            json!({ "path": "target", "old": "original", "new": "new" }),
            FailurePoint::Write,
            "/remote/target",
        ),
    ] {
        let computer = FailingComputer(point);
        let out = match name {
            "read" => bruh_core::tools::Read::default().run_on(args, &ctx, &computer).await,
            "write" => {
                bruh_core::tools::Write::default()
                    .run_on(args, &ctx, &computer)
                    .await
            }
            "edit" => {
                bruh_core::tools::Edit::default()
                    .run_on(args, &ctx, &computer)
                    .await
            }
            _ => unreachable!(),
        };
        let ToolOut::Done(done) = out else {
            panic!("file tools must return immediately")
        };
        assert!(done.is_error);
        assert_eq!(done.text, format!("{path}: {SUMMARY}"));
        assert!(!done.text.contains(SECRET));
    }
}

struct FailingConnector;
#[async_trait]
impl Connector for FailingConnector {
    async fn connect(&self) -> Result<Connected> {
        Err(failure())
    }
}

#[tokio::test]
async fn connection_error_cache_is_model_safe_but_original_human_error_keeps_report() {
    let (_dir, _registry, catalog) = fixture(true);
    let failing = ComputerConfig {
        endpoint: "test transport".into(),
        working_directory: "remote cwd".into(),
        identity: None,
        connector: Arc::new(FailingConnector),
    };
    let error = catalog
        .attach(&catalog.root(), "remote", failing)
        .await
        .unwrap_err();
    assert!(diagnostic_error(&error).contains(SECRET));
    let inventory = BTreeMap::from([(
        "remote".into(),
        ComputerSpec::Ssh(ssh::SshConfig::destination("fixture@offline.invalid").unwrap()),
    )]);
    let entries = catalog.list(&catalog.root(), &inventory);
    let remote = entries.iter().find(|entry| entry.id == "remote").unwrap();
    assert_eq!(remote.error.as_deref(), Some(SUMMARY));
    assert!(!serde_json::to_string(&entries).unwrap().contains(SECRET));
}
