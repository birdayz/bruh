use super::*;
use tokio::{net::UnixListener, sync::mpsc};

struct Server(JoinHandle<()>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn config() -> policy::Config {
    policy::Config {
        memory_limit_bytes: 1024 << 20,
        memory_request_bytes: 128 << 20,
    }
}

fn api_server(
    path: &Path,
    replies: Vec<(u16, serde_json::Value)>,
) -> (Server, mpsc::UnboundedReceiver<String>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(path).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        for (status, value) in replies {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse::<usize>().unwrap();
                }
                request.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            request.push_str(std::str::from_utf8(&body).unwrap());
            tx.send(request).unwrap();
            let body = value.to_string();
            reader
                .get_mut()
                .write_all(
                    format!(
                        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
    });
    (Server(task), rx)
}

#[derive(Clone, Copy)]
enum Reply {
    Fresh,
    WrongNonce,
    OldGuest,
    Oversized,
    Incomplete,
    Block,
}

fn guest_server(path: &Path, reply: Reply) -> (Server, mpsc::UnboundedReceiver<String>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(path).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, format!("CONNECT {}\n", vm::CONTROL_PORT));
            reader.get_mut().write_all(b"OK 1234\n").await.unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let nonce = line
                .strip_prefix("memory-stats ")
                .unwrap()
                .trim()
                .to_owned();
            tx.send(nonce.clone()).unwrap();
            let response = match reply {
                Reply::Fresh | Reply::WrongNonce => vm::MemoryStats {
                    nonce: if matches!(reply, Reply::WrongNonce) {
                        "0".repeat(32)
                    } else {
                        nonce
                    },
                    total_bytes: 1024 << 20,
                    available_bytes: 768 << 20,
                    major_faults: 5,
                }
                .to_line()
                .unwrap(),
                Reply::OldGuest => b"error unknown control command\n".to_vec(),
                Reply::Oversized => vec![b'x'; vm::LIMIT + 1],
                Reply::Incomplete => b"{}".to_vec(),
                Reply::Block => {
                    let mut remaining = Vec::new();
                    reader.read_to_end(&mut remaining).await.unwrap();
                    continue;
                }
            };
            // An oversized response can be rejected before the server finishes.
            let _ = reader.get_mut().write_all(&response).await;
        }
    });
    (Server(task), rx)
}

fn device() -> serde_json::Value {
    json!({"amount_mib": 64, "deflate_on_oom": true, "stats_polling_interval_s": 1})
}
fn stats() -> serde_json::Value {
    json!({"actual_pages": 0, "target_pages": 0, "available_memory": 1, "total_memory": 2})
}

#[tokio::test]
async fn probe_is_fresh_and_rejects_old_malformed_or_unbounded_replies() {
    for reply in [
        Reply::Fresh,
        Reply::WrongNonce,
        Reply::OldGuest,
        Reply::Oversized,
        Reply::Incomplete,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("vsock");
        let (_server, mut requests) = guest_server(&socket, reply);
        let result = probe(&socket).await;
        if matches!(reply, Reply::Fresh) {
            let first = result.unwrap();
            let second = probe(&socket).await.unwrap();
            assert_ne!(first.nonce, second.nonce);
            assert_eq!(first.nonce, requests.recv().await.unwrap());
            assert_eq!(second.nonce, requests.recv().await.unwrap());
        } else {
            assert!(result.is_err());
        }
    }
}

#[tokio::test]
async fn probe_has_a_bounded_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("vsock");
    let (_server, _requests) = guest_server(&socket, Reply::Block);
    let error = timeout(Duration::from_secs(2), probe(&socket))
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("timed out"));
}

#[tokio::test]
async fn sample_uses_guest_memory_and_requires_driver_queue() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::new(dir.path());
    let (_guest, _requests) = guest_server(&endpoint.vsock, Reply::Fresh);
    let (_api, _requests) = api_server(
        &endpoint.api,
        vec![
            (200, stats()),
            (200, json!({"actual_pages": 0, "target_pages": 0})),
        ],
    );
    let sample = endpoint.sample(Instant::now(), 17).await.unwrap();
    assert_eq!(sample.sample_generation, 17);
    assert_eq!(sample.available_bytes, 768 << 20);
    assert_eq!(sample.total_bytes, 1024 << 20);
    assert!(endpoint.sample(Instant::now(), 18).await.is_err());
}

#[tokio::test]
async fn restore_without_device_never_hotplugs_and_cold_opt_out_never_queries() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        prepare(dir.path(), false, false, config())
            .await
            .unwrap()
            .is_none()
    );
    let (_api, mut requests) = api_server(
        &dir.path().join(API_SOCKET),
        vec![(400, json!({"fault_message": "No balloon device"}))],
    );
    assert!(
        prepare(dir.path(), true, true, config())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        requests
            .recv()
            .await
            .unwrap()
            .starts_with("GET /balloon HTTP/1.1")
    );
    assert!(requests.recv().await.is_none());
}

#[tokio::test]
async fn restore_old_guest_or_opt_out_deflates_and_patch_failure_is_fatal() {
    for enabled in [true, false] {
        for patch_status in [204, 400] {
            let dir = tempfile::tempdir().unwrap();
            let (_guest, _probes) = guest_server(&dir.path().join(VSOCK_SOCKET), Reply::OldGuest);
            let (_api, mut requests) = api_server(
                &dir.path().join(API_SOCKET),
                vec![(200, device()), (patch_status, json!(null))],
            );
            let result = prepare(dir.path(), enabled, true, config()).await;
            if patch_status == 204 {
                assert!(result.unwrap().is_none());
            } else {
                assert!(result.is_err());
            }
            assert!(
                requests
                    .recv()
                    .await
                    .unwrap()
                    .starts_with("GET /balloon HTTP/1.1")
            );
            let patch = requests.recv().await.unwrap();
            assert!(patch.starts_with("PATCH /balloon HTTP/1.1"));
            assert!(patch.ends_with("{\"amount_mib\":0}"));
        }
    }
}

#[tokio::test]
async fn legacy_small_request_restore_is_unmanaged_but_cold_boot_is_refused() {
    let small = policy::Config {
        memory_request_bytes: 64 << 20,
        ..config()
    };
    let dir = tempfile::tempdir().unwrap();
    // Refuse direct cold runtime callers before even querying the device.
    let error = prepare(dir.path(), true, false, small).await.err().unwrap();
    assert!(error.to_string().contains("128 MiB"));
    assert!(
        prepare(dir.path(), false, false, small)
            .await
            .unwrap()
            .is_none()
    );
    for patch_status in [204, 400] {
        let dir = tempfile::tempdir().unwrap();
        let (_api, mut requests) = api_server(
            &dir.path().join(API_SOCKET),
            vec![(200, device()), (patch_status, json!(null))],
        );
        // No guest probe socket: low requests must never become managed.
        let result = prepare(dir.path(), true, true, small).await;
        if patch_status == 204 {
            assert!(result.unwrap().is_none());
        } else {
            assert!(result.is_err());
        }
        assert!(
            requests
                .recv()
                .await
                .unwrap()
                .starts_with("GET /balloon HTTP/1.1")
        );
        let patch = requests.recv().await.unwrap();
        assert!(patch.starts_with("PATCH /balloon HTTP/1.1"));
        assert!(patch.ends_with("{\"amount_mib\":0}"));
    }
    let (_api, _requests) = api_server(
        &dir.path().join(API_SOCKET),
        vec![(400, json!({"fault_message": "No balloon device"}))],
    );
    assert!(
        prepare(dir.path(), true, true, small)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn resume_before_thaw_remains_parked() {
    let handle = Handle(Arc::new(Mutex::new(Gate {
        running: true,
        frozen: false,
        policy: policy::State::default(),
        actual_bytes: 0,
        target_bytes: 0,
    })));
    handle.frozen(true).await;
    handle.running(false).await;
    handle.running(true).await;
    assert!(!handle.0.lock().await.active());
    handle.frozen(false).await;
    assert!(handle.0.lock().await.active());
}

#[tokio::test]
async fn stop_drains_blocked_probe_and_drop_aborts_it() {
    for explicit in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::new(dir.path());
        let (_guest, mut requests) = guest_server(&endpoint.vsock, Reply::Block);
        let controller = Controller::spawn(endpoint, config());
        let handle = controller.handle();
        timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(handle.0.try_lock().is_err());
        if explicit {
            timeout(Duration::from_millis(1200), controller.stop())
                .await
                .unwrap();
        } else {
            drop(controller);
        }
        drop(
            timeout(Duration::from_millis(200), handle.0.lock())
                .await
                .unwrap(),
        );
        assert!(
            timeout(Duration::from_millis(1100), requests.recv())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn parking_waits_for_inflight_probe_and_prevents_more_polling() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::new(dir.path());
    let (_guest, mut probes) = guest_server(&endpoint.vsock, Reply::Fresh);
    let (_api, mut requests) = api_server(&endpoint.api, vec![(200, stats())]);
    let controller = Controller::spawn(endpoint, config());
    timeout(Duration::from_secs(2), probes.recv())
        .await
        .unwrap()
        .unwrap();
    controller.handle().frozen(true).await;
    assert!(
        requests
            .recv()
            .await
            .unwrap()
            .starts_with("GET /balloon/statistics")
    );
    controller.handle().running(false).await;
    controller.handle().running(true).await;
    assert!(
        timeout(Duration::from_millis(1100), probes.recv())
            .await
            .is_err()
    );
    controller.stop().await;
}

#[tokio::test]
async fn missing_telemetry_requests_zero_instead_of_inflating() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::new(dir.path());
    let (_guest, _probes) = guest_server(&endpoint.vsock, Reply::OldGuest);
    let (_api, mut requests) = api_server(&endpoint.api, vec![(204, json!(null))]);
    let controller = Controller::spawn(endpoint, config());
    let patch = timeout(Duration::from_secs(2), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(patch.starts_with("PATCH /balloon HTTP/1.1"));
    assert!(patch.ends_with("{\"amount_mib\":0}"));
    controller.stop().await;
}
