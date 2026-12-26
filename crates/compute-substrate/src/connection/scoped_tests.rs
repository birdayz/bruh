use super::*;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tower::ServiceExt;

const SECRET: &str = "execution-only-memory-test-token-at-least-32";
const NONCE: &str = "00000000-0000-0000-0000-000000000001";
struct Memory {
    router: Router,
    opened: AtomicUsize,
    carriers: Mutex<Vec<tokio::task::AbortHandle>>,
}
#[async_trait::async_trait]
impl Sessions for Memory {
    async fn open(&self) -> Result<tokio::io::DuplexStream> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        let (mut wire, server) = tokio::io::duplex(4096);
        let router = self.router.clone();
        tokio::spawn(async move {
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(server), TowerToHyperService::new(router))
                .with_upgrades()
                .await;
        });
        let (controller, mut relay) = tokio::io::duplex(4096);
        let carrier =
            tokio::spawn(async move { tokio::io::copy_bidirectional(&mut wire, &mut relay).await });
        self.carriers.lock().unwrap().push(carrier.abort_handle());
        let mut request = "ws://fixture/bruh/v1/session".into_client_request()?;
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {SECRET}").parse()?);
        request
            .headers_mut()
            .insert("bruh-actor-uid", "source".parse()?);
        let (ws, _) = tokio_tungstenite::client_async(request, controller).await?;
        Ok(super::super::session(ws))
    }
}
async fn fixture() -> (tempfile::TempDir, Arc<Memory>, Arc<dyn Computer>) {
    let dir = tempfile::tempdir().unwrap();
    tokio::fs::write(dir.path().join("uid"), "source")
        .await
        .unwrap();
    let router = bruh_sandbox_guestd::network::router_with_identity(
        SECRET.into(),
        Some(dir.path().join("uid")),
    )
    .unwrap();
    let memory = Arc::new(Memory {
        router,
        opened: AtomicUsize::new(0),
        carriers: Mutex::new(vec![]),
    });
    let computer: Arc<dyn Computer> = Arc::new(Scoped(memory.clone()));
    (dir, memory, computer)
}
async fn gate(memory: &Memory, method: &str) -> StatusCode {
    memory
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(format!("/bruh/v1/checkpoint/{NONCE}"))
                .header("authorization", format!("Bearer {SECRET}"))
                .header("bruh-actor-uid", "source")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}
async fn capture(memory: &Memory) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match gate(memory, "POST").await {
                StatusCode::NO_CONTENT => break,
                StatusCode::CONFLICT => tokio::time::sleep(Duration::from_millis(5)).await,
                other => panic!("unexpected admission: {other}"),
            }
        }
    })
    .await
    .unwrap();
}
async fn started(dir: &Path) -> String {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let pid = tokio::fs::read_to_string(dir.join("pid"))
                .await
                .unwrap_or_default();
            if !pid.trim().is_empty() {
                break pid.trim().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}
/// Whether process `pid` exists: ps answers on Linux and macOS alike.
fn running(pid: &str) -> bool {
    std::process::Command::new("ps")
        .args(["-p", pid])
        .output()
        .unwrap()
        .status
        .success()
}

fn command(dir: &Path) -> ExecRequest {
    ExecRequest {
        command: "echo $$ > pid; while [ ! -f release ]; do sleep 0.01; done; printf survived"
            .into(),
        cwd: dir.into(),
        timeout: Duration::from_secs(30),
    }
}
#[tokio::test]
async fn retained_computer_handles_release_idle_sessions_and_work_after_checkpoint() {
    let (dir, memory, computer) = fixture().await;
    let retained = computer.clone();
    let data: Vec<u8> = (0..200_000).map(|n| (n % 251) as u8).collect();
    let folder = dir.path().join("nested");
    computer.create_dir_all(&folder).await.unwrap();
    let path = folder.join("payload");
    computer.write(&path, &data).await.unwrap();
    assert_eq!(computer.read(&path).await.unwrap(), data);
    // All chunks in one file transfer share ONE connection, not one per chunk.
    assert_eq!(memory.opened.load(Ordering::SeqCst), 3);
    capture(&memory).await;
    assert!(computer.write(&path, b"not accepted").await.is_err());
    assert_eq!(tokio::fs::read(&path).await.unwrap(), data);
    assert_eq!(gate(&memory, "DELETE").await, StatusCode::NO_CONTENT);
    assert_eq!(retained.read(&path).await.unwrap(), data);
    capture(&memory).await;
}
#[tokio::test]
async fn guest_creation_checks_files_and_dangling_links_at_the_destination() {
    let (dir, _memory, computer) = fixture().await;
    let path = dir.path().join("with spaces'and quotes");
    let error = computer.read(&path).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(!computer.entry_exists(&path).await.unwrap());
    computer.write_new(&path, b"keep").await.unwrap();
    assert!(computer.write_new(&path, b"overwritten").await.is_err());
    assert_eq!(computer.read(&path).await.unwrap(), b"keep");

    let link = dir.path().join("dangling ' link");
    let target = dir.path().join("missing target");
    tokio::fs::symlink(&target, &link).await.unwrap();
    assert!(computer.entry_exists(&link).await.unwrap());
    assert!(computer.write_new(&link, b"followed").await.is_err());
    assert_eq!(tokio::fs::read_link(&link).await.unwrap(), target);
    assert!(!target.exists());

    // stat cannot examine an entry beneath a non-directory, and ReadFile
    // reports a more specific error than NotFound rather than allowing a write.
    let bad = path.join("child");
    assert!(computer.entry_exists(&bad).await.is_err());
    assert!(computer.write_new(&bad, b"invalid").await.is_err());
    assert_eq!(computer.read(&path).await.unwrap(), b"keep");
}

#[tokio::test]
async fn active_command_blocks_snapshot_without_losing_its_output() {
    let (dir, memory, computer) = fixture().await;
    let runner = computer.clone();
    let request = command(dir.path());
    let job = tokio::spawn(async move { runner.exec(request).await });
    let pid = started(dir.path()).await;
    assert_eq!(gate(&memory, "POST").await, StatusCode::CONFLICT);
    assert!(running(&pid));
    tokio::fs::write(dir.path().join("release"), b"")
        .await
        .unwrap();
    let output = job.await.unwrap().unwrap();
    assert_eq!(output.output, b"survived");
    assert_eq!(output.exit_code, 0);
    capture(&memory).await;
    assert_eq!(gate(&memory, "DELETE").await, StatusCode::NO_CONTENT);
    assert_eq!(
        computer.read(&dir.path().join("release")).await.unwrap(),
        b""
    );
}
#[tokio::test]
async fn cancellation_drains_before_admission_and_does_not_revoke_logical_computer() {
    let (dir, memory, computer) = fixture().await;
    let runner = computer.clone();
    let request = command(dir.path());
    let job = tokio::spawn(async move { runner.exec(request).await });
    let pid = started(dir.path()).await;
    job.abort();
    assert!(matches!(job.await, Err(error) if error.is_cancelled()));
    capture(&memory).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while running(&pid) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(gate(&memory, "DELETE").await, StatusCode::NO_CONTENT);
    computer
        .write(&dir.path().join("after"), b"still connected")
        .await
        .unwrap();
}
#[tokio::test]
async fn unexpected_disconnect_reports_uncertainty_without_replaying_command() {
    let (dir, memory, computer) = fixture().await;
    let request = command(dir.path());
    let job = tokio::spawn(async move { computer.exec(request).await });
    started(dir.path()).await;
    memory.carriers.lock().unwrap()[0].abort();
    let error = match tokio::time::timeout(Duration::from_secs(3), job)
        .await
        .unwrap()
        .unwrap()
    {
        Ok(_) => panic!("lost execution transport succeeded"),
        Err(error) => error,
    };
    assert!(format!("{error:#}").contains("uncertain"), "{error:#}");
    // Not replayed on a new session.
    assert_eq!(memory.opened.load(Ordering::SeqCst), 1);
    capture(&memory).await;
}
