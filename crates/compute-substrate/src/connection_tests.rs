//! Real HTTP upgrade, WebSocket framing and GuestService over memory streams, no sockets.
use super::*;
use bruh_core::computer::{Computer, ExecRequest};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use std::time::Duration;
use tokio::task::JoinHandle;

const SECRET: &str = "execution-only-fixture-secret-at-least-32";
fn server() -> (tokio::io::DuplexStream, JoinHandle<()>) {
    let (client, server) = tokio::io::duplex(4096);
    let router = bruh_sandbox_guestd::network::router(SECRET.into()).unwrap();
    let task = tokio::spawn(async move {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(server), TowerToHyperService::new(router))
            .with_upgrades()
            .await;
    });
    (client, task)
}
async fn fixture() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let config: Config = serde_json::from_value(serde_json::json!({
        "api_url":"https://api.test", "gateway_url":"https://actors.test", "atespace":"test", "template":"test",
        "api_token_file":dir.path().join("api"), "sandbox_token_file":dir.path().join("sandbox")
    })).unwrap();
    tokio::fs::write(
        &config.api_token_file,
        "api-secret-never-forwarded-to-the-actor",
    )
    .await
    .unwrap();
    tokio::fs::write(&config.sandbox_token_file, SECRET)
        .await
        .unwrap();
    (dir, config)
}
async fn socket(config: &Config) -> tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream> {
    let (io, _task) = server();
    tokio_tungstenite::client_async(request(config, "actor").await.unwrap(), io)
        .await
        .unwrap()
        .0
}
/// A computer over exactly one session: a second connection attempt fails.
async fn over(stream: tokio::io::DuplexStream) -> std::sync::Arc<GuestComputer> {
    struct Once(std::sync::Mutex<Option<tokio::io::DuplexStream>>);
    #[async_trait::async_trait]
    impl Sessions for Once {
        async fn open(&self) -> Result<tokio::io::DuplexStream> {
            self.0
                .lock()
                .unwrap()
                .take()
                .context("the only session was used")
        }
    }
    let computer = GuestComputer::new(
        channel(std::sync::Arc::new(Once(std::sync::Mutex::new(Some(
            stream,
        )))))
        .guest_service(),
    );
    computer.check().await.unwrap();
    std::sync::Arc::new(computer)
}
#[tokio::test]
async fn upgrade_routes_only_execution_credentials_and_rejects_bad_auth() {
    let (_dir, config) = fixture().await;
    let req = request(&config, "actor").await.unwrap();
    assert_eq!(req.uri().to_string(), "wss://actors.test/bruh/v1/session");
    assert_eq!(req.headers()["ate-target-actor"], "test/actor");
    assert_eq!(req.headers()["authorization"], format!("Bearer {SECRET}"));
    assert!(req.headers()["authorization"].is_sensitive());
    for auth in [None, Some("Bearer incorrect")] {
        let (io, task) = server();
        let mut req = request(&config, "actor").await.unwrap();
        req.headers_mut().remove("authorization");
        if let Some(value) = auth {
            req.headers_mut()
                .insert("authorization", value.parse().unwrap());
        }
        let error = tokio_tungstenite::client_async(req, io).await.unwrap_err();
        match error {
            tokio_tungstenite::tungstenite::Error::Http(response) => {
                assert_eq!(response.status(), 401)
            }
            other => panic!("unexpected error: {other}"),
        }
        task.await.unwrap();
    }
    tokio::fs::write(&config.api_token_file, SECRET)
        .await
        .unwrap();
    assert!(request(&config, "actor").await.is_err());
}
#[tokio::test]
async fn websocket_exec_files_and_cancellation_over_guest_service() {
    let (dir, config) = fixture().await;
    let client = over(session(socket(&config).await)).await;
    let data: Vec<u8> = (0..200_000).map(|n| (n % 251) as u8).collect();
    let path = dir.path().join("data");
    client.write(&path, &data).await.unwrap();
    assert_eq!(client.read(&path).await.unwrap(), data);
    let out = client
        .exec(ExecRequest {
            command: "printf streamed; exit 7".into(),
            cwd: dir.path().into(),
            timeout: Duration::from_secs(5),
        })
        .await
        .unwrap();
    assert_eq!(out.exit_code, 7);
    assert_eq!(out.output, b"streamed");
    let worker = client.clone();
    let cwd = dir.path().to_path_buf();
    let job = tokio::spawn(async move {
        worker
            .exec(ExecRequest {
                command: "echo $$ > pid; sleep 60".into(),
                cwd,
                timeout: Duration::from_secs(90),
            })
            .await
    });
    let pidfile = dir.path().join("pid");
    tokio::time::timeout(Duration::from_secs(3), async {
        while tokio::fs::read_to_string(&pidfile)
            .await
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let pid = tokio::fs::read_to_string(pidfile).await.unwrap();
    job.abort();
    let _ = job.await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while std::path::Path::new(&format!("/proc/{}", pid.trim())).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Cancellation does not poison another operation on the same connection.
    assert_eq!(client.read(&path).await.unwrap(), data);
    drop(client);
}
#[tokio::test]
async fn lost_carrier_reports_uncertainty_and_revokes_the_remote_command() {
    let (dir, config) = fixture().await;
    let (mut server_io, _server) = server();
    let (io, mut bridge) = tokio::io::duplex(4096);
    let carrier =
        tokio::spawn(
            async move { tokio::io::copy_bidirectional(&mut server_io, &mut bridge).await },
        );
    let ws = tokio_tungstenite::client_async(request(&config, "actor").await.unwrap(), io)
        .await
        .unwrap()
        .0;
    let client = over(session(ws)).await;
    let cwd = dir.path().to_path_buf();
    let job = tokio::spawn(async move {
        client
            .exec(ExecRequest {
                command: "echo $$ > pid; sleep 60".into(),
                cwd,
                timeout: Duration::from_secs(90),
            })
            .await
    });
    let pidfile = dir.path().join("pid");
    let pid = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let text = tokio::fs::read_to_string(&pidfile)
                .await
                .unwrap_or_default();
            if !text.trim().is_empty() {
                break text;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    carrier.abort();
    let _ = carrier.await;
    let result = tokio::time::timeout(Duration::from_secs(3), job)
        .await
        .unwrap()
        .unwrap();
    let Err(error) = result else {
        panic!("lost transport reported success")
    };
    assert!(format!("{error:#}").contains("uncertain"), "{error:#}");
    tokio::time::timeout(Duration::from_secs(3), async {
        while std::path::Path::new(&format!("/proc/{}", pid.trim())).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unsupported_and_oversize_messages_close_the_session() {
    let (_dir, config) = fixture().await;
    for message in [
        Message::Text("not-protobuf".into()),
        Message::Binary(vec![0; 65537].into()),
    ] {
        let mut ws = socket(&config).await;
        // A frame-size failure may close while the send is still flushing.
        let _ = ws.send(message).await;
        let response = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap();
        assert!(!matches!(response, Some(Ok(Message::Binary(_)))));
    }
}
