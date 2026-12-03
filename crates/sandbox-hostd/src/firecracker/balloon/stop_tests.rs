use super::*;
use tokio::{net::UnixListener, sync::oneshot};

#[tokio::test]
async fn vmm_exit_stops_balloon_polling_even_without_an_exit_subscriber() {
    use crate::{backend::RuntimeObservation, runtime::RuntimeHandle};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::process::Stdio;

    let directory = tempfile::tempdir().unwrap();
    let runtime = super::super::tests::disk_runtime(directory.path(), 1 << 30);
    let controller = Controller::spawn(
        Endpoint::new(directory.path()),
        policy::Config {
            memory_limit_bytes: 1024 << 20,
            memory_request_bytes: 128 << 20,
        },
    );
    // Keep this helper independent of guest/API sockets. The polling task is
    // still owned and must be joined, not left looping behind an inactive gate.
    controller.handle().running(false).await;
    let polling = controller.task.as_ref().unwrap().abort_handle();
    runtime
        .inner
        .balloons
        .lock()
        .unwrap()
        .insert("inc-a".into(), controller);
    runtime.inner.running.lock().unwrap().insert("inc-a".into());
    let mut child = tokio::process::Command::new("/bin/sh")
        .args(["-c", "read line"])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id().unwrap() as i32, 0) };
    assert!(raw >= 0);
    let handle = RuntimeHandle {
        id: "inc-a".into(),
        bundle: runtime.bundle("inc-a"),
        cgroup: runtime.cgroup("inc-a"),
        asset_id: String::new(),
        bundle_inode: 1,
        cgroup_inode: 2,
        profile: super::super::SECURITY_PROFILE.into(),
    };
    runtime
        .watch_exit(&handle, unsafe { OwnedFd::from_raw_fd(raw as i32) })
        .unwrap();
    // Deliberately no broadcast receiver: missed notifications cannot keep a
    // definitely dead incarnation's telemetry loop alive.
    drop(child.stdin.take());
    timeout(Duration::from_secs(2), async {
        while !polling.is_finished() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(runtime.inner.balloons.lock().unwrap().is_empty());
    assert!(!runtime.inner.running.lock().unwrap().contains("inc-a"));
    assert_eq!(
        runtime.observe("inc-a").await.unwrap(),
        RuntimeObservation::Absent
    );
    child.wait().await.unwrap();
}

#[tokio::test]
async fn cancelled_stop_aborts_instead_of_detaching_its_owned_polling_task() {
    let directory = tempfile::tempdir().unwrap();
    let mut controller = Controller::spawn(
        Endpoint::new(directory.path()),
        policy::Config {
            memory_limit_bytes: 1024 << 20,
            memory_request_bytes: 128 << 20,
        },
    );
    controller.task.take().unwrap().abort();
    // Model an admitted poll that has not completed yet, without any sockets.
    let task = tokio::spawn(std::future::pending::<()>());
    let polling = task.abort_handle();
    controller.task = Some(task);
    let stopping = tokio::spawn(controller.stop());
    tokio::task::yield_now().await;
    assert!(!stopping.is_finished());
    stopping.abort();
    assert!(stopping.await.unwrap_err().is_cancelled());
    timeout(Duration::from_secs(1), async {
        while !polling.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn explicit_stop_drains_written_patch_until_ack() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::new(dir.path());
    // Missing guest socket makes the first tick request safe deflation.
    std::fs::create_dir_all(endpoint.api.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(&endpoint.api).unwrap();
    let (written, received) = oneshot::channel();
    let (ack, proceed) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        loop {
            let mut byte = [0];
            stream.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
            if request.ends_with(b"{\"amount_mib\":0}") {
                break;
            }
        }
        written.send(()).unwrap();
        proceed.await.unwrap();
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_millis(1100), listener.accept())
                .await
                .is_err()
        );
    });
    let controller = Controller::spawn(
        endpoint,
        policy::Config {
            memory_limit_bytes: 1024 << 20,
            memory_request_bytes: 128 << 20,
        },
    );
    received.await.unwrap();
    let stopping = tokio::spawn(controller.stop());
    sleep(Duration::from_millis(50)).await;
    assert!(
        !stopping.is_finished(),
        "stop must not drop a written PATCH before its ACK"
    );
    ack.send(()).unwrap();
    timeout(Duration::from_millis(200), stopping)
        .await
        .unwrap()
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn failed_lifecycle_deflation_is_not_silently_accepted() {
    let dir = tempfile::tempdir().unwrap();
    assert!(deflate_unmanaged(dir.path()).await.is_err());
    let socket = dir.path().join(API_SOCKET);
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        loop {
            let mut byte = [0];
            stream.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
            if request.ends_with(b"{\"amount_mib\":0}") {
                break;
            }
        }
        assert!(request.starts_with(b"PATCH /balloon "));
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    deflate_unmanaged(dir.path()).await.unwrap();
    server.await.unwrap();
}
