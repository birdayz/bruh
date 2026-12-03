use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn endpoints() {
    assert_eq!(
        Endpoint::parse("/run/x.sock").unwrap(),
        Endpoint::Unix("/run/x.sock".into())
    );
    assert_eq!(
        Endpoint::parse("unix:///run/x.sock").unwrap(),
        Endpoint::Unix("/run/x.sock".into())
    );
    assert_eq!(
        Endpoint::parse("ssh://user@vm-host:2222").unwrap(),
        Endpoint::Ssh {
            user: Some("user".into()),
            host: "vm-host".into(),
            port: Some(2222)
        }
    );
    assert_eq!(
        Endpoint::parse("ssh://vm-host/").unwrap(),
        Endpoint::Ssh {
            user: None,
            host: "vm-host".into(),
            port: None
        }
    );
    assert_eq!(
        Endpoint::parse("ssh://[::1]:22").unwrap(),
        Endpoint::Ssh {
            user: None,
            host: "::1".into(),
            port: Some(22)
        }
    );
    for bad in [
        "relative.sock",
        "ssh://",
        "ssh://-oProxyCommand=x",
        "ssh://-l@host",
        "ssh://host:0",
        "ssh://host:99999",
        "ssh://host:port",
        "ssh://ho st",
        "ssh://host/path",
        "ssh://a;b",
        "ssh://u@v@host",
    ] {
        assert!(Endpoint::parse(bad).is_err(), "{bad}");
    }
    for text in ["ssh://user@vm-host:2222", "ssh://[::1]", "/run/x.sock"] {
        assert_eq!(Endpoint::parse(text).unwrap().to_string(), text);
    }
}

#[test]
fn ssh_arguments() {
    assert_eq!(
        ssh_args(
            Some("user"),
            "vm-host",
            Some(2222),
            DEFAULT_REMOTE_COMMAND
        ),
        [
            "-o",
            "BatchMode=yes",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-T",
            "-e",
            "none",
            "-p",
            "2222",
            "--",
            "user@vm-host",
            "bruh sandbox dial-stdio"
        ]
    );
    let args = ssh_args(None, "h", None, "~/bin/bruh sandbox");
    assert_eq!(&args[9..], ["--", "h", "~/bin/bruh sandbox dial-stdio"]);
    // Frozen explicit commands are not rewritten during the CLI migration.
    let args = ssh_args(None, "h", None, "~/bin/bruh-sandbox");
    assert_eq!(&args[9..], ["--", "h", "~/bin/bruh-sandbox dial-stdio"]);
    let args = ssh_args(None, "h", None, "'/opt/bruh tools/bruh' sandbox");
    assert_eq!(
        &args[9..],
        ["--", "h", "'/opt/bruh tools/bruh' sandbox dial-stdio"]
    );
}

fn sh(script: &str) -> SshStream {
    SshStream::spawn_program("sh", &["-c".into(), script.into()]).unwrap()
}

#[tokio::test]
async fn ssh_stream_carries_bytes_and_reports_stderr() {
    let mut stream = sh("cat");
    stream.write_all(b"hello").await.unwrap();
    stream.shutdown().await.unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).await.unwrap();
    assert_eq!(out, "hello");

    let mut stream = sh("echo 'Host key verification failed.' >&2; exit 255");
    let error = stream.read_to_end(&mut vec![]).await.unwrap_err();
    assert_eq!(error.to_string(), "ssh: Host key verification failed.");
}

#[tokio::test]
async fn dropping_the_stream_kills_the_process_group() {
    let dir = tempfile_dir();
    let pidfile = dir.join("pid");
    let mut stream = sh(&format!(
        "sleep 1000 & echo $! > {}; echo started; wait",
        pidfile.display()
    ));
    let mut line = [0u8; 8];
    stream.read_exact(&mut line).await.unwrap();
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    drop(stream);
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // Gone, or a zombie waiting for its (also killed) parent's reaper.
        if state.is_empty() || state.split_whitespace().nth(2) == Some("Z") {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
    }
    panic!("the ssh stand-in's child {pid} survived");
}

fn tempfile_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bruh-sandbox-api-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A peer that stops answering without closing (a sleeping laptop, a lost
/// network) fails the connection within the keepalive timeout instead of
/// hanging every call on it.
#[tokio::test]
async fn keepalive_gives_up_on_a_silent_peer() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let frozen = Arc::new(AtomicBool::new(false));
    let connector = {
        let frozen = frozen.clone();
        tower::service_fn(move |_: http::Uri| {
            let frozen = frozen.clone();
            async move {
                let (client, relay_client) = tokio::io::duplex(64 * 1024);
                let (relay_server, server) = tokio::io::duplex(64 * 1024);
                // A server answering every request with a gRPC error.
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(|_request| async {
                        Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .header("content-type", "application/grpc")
                                .header("grpc-status", "5")
                                .header("grpc-message", "fake")
                                .body(String::new())
                                .unwrap(),
                        )
                    });
                    let _ = hyper::server::conn::http2::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    )
                    .serve_connection(hyper_util::rt::TokioIo::new(server), service)
                    .await;
                });
                // A relay that goes silent, both ways, when frozen.
                tokio::spawn(async move {
                    let (a_read, a_write) = tokio::io::split(relay_client);
                    let (b_read, b_write) = tokio::io::split(relay_server);
                    let pipe = |frozen: Arc<AtomicBool>| {
                        move |mut from: tokio::io::ReadHalf<tokio::io::DuplexStream>,
                              mut to: tokio::io::WriteHalf<tokio::io::DuplexStream>| async move {
                            let mut buffer = [0u8; 4096];
                            loop {
                                let Ok(n) = from.read(&mut buffer).await else { return };
                                if n == 0 {
                                    return;
                                }
                                while frozen.load(Ordering::SeqCst) {
                                    tokio::time::sleep(Duration::from_millis(10)).await;
                                }
                                if to.write_all(&buffer[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    };
                    let up = pipe(frozen.clone())(a_read, b_write);
                    let down = pipe(frozen)(b_read, a_write);
                    tokio::join!(up, down);
                });
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(client))
            }
        })
    };
    let channel = Channel::with_connector_keepalive(
        connector,
        Duration::from_millis(100),
        Duration::from_millis(300),
    );
    let call = || async {
        channel
            .guest_service()
            .get_guest(crate::pb::GetGuestRequest::default())
            .await
    };
    let error = call().await.unwrap_err();
    assert_eq!(error.code, connectrpc::ErrorCode::NotFound, "{error}");
    frozen.store(true, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let error = tokio::time::timeout(Duration::from_secs(5), call())
        .await
        .expect("a call on a silent connection hung")
        .unwrap_err();
    assert_ne!(error.code, connectrpc::ErrorCode::NotFound, "{error}");
    assert!(started.elapsed() < Duration::from_secs(3));

    // Once the peer answers again, the next call opens a new connection.
    frozen.store(false, Ordering::SeqCst);
    let reconnected = call().await.unwrap_err();
    assert_eq!(
        reconnected.code,
        connectrpc::ErrorCode::NotFound,
        "{reconnected}"
    );
}
