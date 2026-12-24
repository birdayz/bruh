//! The daemon binary runs only in a Linux guest (docs/specs/platforms.md).
#![cfg(target_os = "linux")]
use std::{process::Stdio, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn bridge_flushes_binary_data_and_exits_when_peer_closes_with_stdin_still_open() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("guest.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let mut bridge = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh-sandbox-guestd"))
        .arg("connect")
        .arg(&socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let _stdin = bridge.stdin.take().unwrap();
    let mut stdout = bridge.stdout.take().unwrap();
    let (mut peer, _) = listener.accept().await.unwrap();
    // No newline, NUL bytes: nothing may wait for a line or a buffer to fill.
    let message = [0u8, 1, 2, 0xff, 0, b'x'];
    peer.write_all(&message).await.unwrap();
    let mut received = [0; 6];
    tokio::time::timeout(Duration::from_secs(2), stdout.read_exact(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received, message);
    drop(peer);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), bridge.wait())
            .await
            .expect("bridge hung on open stdin")
            .unwrap()
            .success()
    );
}

/// What the host does: GuestService over HTTP/2 through `connect`'s stdio,
/// and plain HTTP/1.1 Connect calls on the guest socket.
#[tokio::test]
async fn guest_service_over_the_connect_bridge_and_http1() {
    use bruh_sandbox_api::{client::Channel, pb};
    let dir = tempfile::tempdir().unwrap();
    let guest = dir.path().join("guest.sock");
    let mut daemon = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh-sandbox-guestd"))
        .arg("serve")
        .arg(&guest)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !guest.exists() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let path = guest.clone();
    let channel = Channel::with_connector(tower::service_fn(move |_: http::Uri| {
        let path = path.clone();
        async move {
            let mut bridge =
                tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh-sandbox-guestd"))
                    .arg("connect")
                    .arg(&path)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()?;
            let io = tokio::io::join(bridge.stdout.take().unwrap(), bridge.stdin.take().unwrap());
            // The bridge exits when the connection closes.
            tokio::spawn(async move { bridge.wait().await });
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(io))
        }
    }));
    let client = channel.guest_service();
    let mut stream = client
        .run(pb::RunRequest {
            process: pb::ProcessSpec {
                argv: vec!["cat".into()],
                working_directory: "/".into(),
                ..Default::default()
            }
            .into(),
            stdin: b"through the bridge".to_vec(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut stdout = Vec::new();
    let mut exited = None;
    while let Some(message) = stream.message().await.unwrap() {
        use pb::__buffa::oneof::process_event::Event;
        match message
            .to_owned_message()
            .event
            .into_option()
            .unwrap()
            .event
        {
            Some(Event::Stdout(data)) => stdout.extend(data),
            Some(Event::Exited(e)) => exited = Some(e.exit_code),
            _ => {}
        }
    }
    assert_eq!(stdout, b"through the bridge");
    assert_eq!(exited, Some(0));

    let mut http1 = tokio::net::UnixStream::connect(&guest).await.unwrap();
    http1
        .write_all(
            b"POST /bruh.sandbox.v1.GuestService/GetGuest HTTP/1.1\r\nHost: localhost\r\n\
              Content-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await
        .unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), http1.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("\"version\""), "{response}");
    daemon.kill().await.unwrap();
}
