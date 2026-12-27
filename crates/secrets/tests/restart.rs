//! What a call with secrets leaves behind (docs/specs/secrets.md): nothing a
//! later process reads back, and no overflow file once its result is blocked.
//! Marker values only.
#![cfg(unix)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bruh_core::process::Journal;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use bruh_core::tools::Bash;
use bruh_secrets::vault::{ListFilter, MemoryVault};
use bruh_secrets::*;
use serde_json::{Value, json};

const MARK: &str = "BENIGN-marker-value-1234";

/// A broker over one login whose password is [`MARK`], and its handle.
async fn broker() -> (Arc<SecretBroker>, String) {
    let vault = Arc::new(MemoryVault::new("bw"));
    vault.insert_login("x", "X", ["https://example.com"], "u", MARK, None);
    let hub = Arc::new(VaultHub::new());
    hub.register(vault);
    let broker = Arc::new(SecretBroker::new(hub));
    let listed = broker.list(None, &ListFilter::default()).await.unwrap();
    let handle = listed.items[0].fields["password"].clone();
    (broker, handle)
}

async fn finish(out: ToolOut) -> Done {
    match out {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(pending) => pending.await,
    }
}

/// The call's result, every prompt it raises approved once.
async fn approved(broker: &Arc<SecretBroker>, tool: &dyn Tool, args: Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::env::temp_dir(),
    };
    let mut changes = broker.subscribe();
    let approve = async {
        loop {
            if let Some(request) = broker.state().await.pending_requests.first() {
                broker
                    .resolve_request(&request.id, ApprovalDecision::ApproveOnce)
                    .unwrap();
                break;
            }
            changes.changed().await.unwrap();
        }
        std::future::pending::<()>().await
    };
    tokio::select! {
        done = async { finish(tool.run(args, &ctx).await).await } => done,
        () = approve => unreachable!(),
    }
}

fn wrap(broker: &Arc<SecretBroker>, inner: Arc<dyn Tool>) -> SecretToolWrapper {
    SecretToolWrapper::new("bash", inner, broker.clone(), "root")
}

#[tokio::test]
async fn a_call_with_a_secret_leaves_no_spool_to_reattach() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("s.jsonl");
    std::fs::write(&journal, "").unwrap();
    let scope = |call: &str| Journal::new(Some(&journal)).with_call(call);
    let (first, handle) = broker().await;
    let args = json!({ "command": format!("echo {handle}") });
    let done = scope("c1")
        .enter(approved(
            &first,
            &wrap(&first, Arc::new(Bash::default())),
            args,
        ))
        .await;
    assert!(
        done.is_error && done.text.contains("blocked"),
        "{}",
        done.text
    );
    // Recovery runs a started command again only if this holds.
    assert!(!bruh_core::spool::ran_here(&journal, "c1"));

    // A command without a secret keeps its spool.
    let ctx = ToolCtx {
        cwd: std::env::temp_dir(),
    };
    let plain = wrap(&first, Arc::new(Bash::default()));
    let done = scope("c2")
        .enter(async { finish(plain.run(json!({ "command": "echo ok" }), &ctx).await).await })
        .await;
    assert!(!done.is_error, "{}", done.text);
    assert!(bruh_core::spool::ran_here(&journal, "c2"));
}

/// `bash`, noting the overflow files of its result before the guard sees it.
struct Noting {
    bash: Bash,
    files: Arc<Mutex<Vec<PathBuf>>>,
}

#[async_trait]
impl Tool for Noting {
    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOut {
        let done = finish(self.bash.run(args, ctx).await).await;
        *self.files.lock().unwrap() = done.spill_files().to_vec();
        ToolOut::Done(done)
    }
}

/// The overflow files of `command`, run with the secret and blocked.
async fn blocked_files(command: impl Fn(&str) -> String) -> Vec<PathBuf> {
    let (broker, handle) = broker().await;
    let files = Arc::default();
    let noting = Noting {
        bash: Bash::default(),
        files: Arc::clone(&files),
    };
    let tool = wrap(&broker, Arc::new(noting));
    let done = approved(&broker, &tool, json!({ "command": command(&handle) })).await;
    assert!(
        done.is_error && done.text.contains("blocked"),
        "{}",
        done.text
    );
    std::mem::take(&mut files.lock().unwrap())
}

#[tokio::test]
async fn a_blocked_result_deletes_every_overflow_file() {
    // The whole output's file and the stream's own.
    let files =
        blocked_files(|handle| format!("echo {handle}; head -c 100000 /dev/zero | tr '\\0' x"))
            .await;
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(files.iter().all(|file| !file.exists()), "{files:?}");

    // Past the cap only together, and past the shown part.
    let files = blocked_files(|handle| {
        format!("head -c 40000 /dev/zero | tr '\\0' x; (head -c 40000 /dev/zero | tr '\\0' y; echo {handle}) >&2")
    })
    .await;
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(!files[0].exists(), "{files:?}");
}

/// A note after the truncation marker must not hide the file from the guard.
#[tokio::test]
async fn an_overflow_file_is_checked_when_a_note_follows_its_marker() {
    let files = blocked_files(|handle| {
        format!("head -c 100000 /dev/zero | tr '\\0' x; echo {handle}; sleep 5 & disown")
    })
    .await;
    assert!(!files.is_empty());
    assert!(files.iter().all(|file| !file.exists()), "{files:?}");
}
