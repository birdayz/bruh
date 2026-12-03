//! Opt-in live TCP/shutdown verification, not part of cargo test.
use anyhow::{Context, Result, ensure};
use bruh_compute_docker::{Provider, docker::Docker, mount, ports};
use bruh_core::computer::{Computer, ExecRequest};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn exec(computer: &Arc<dyn Computer>, command: &str) -> Result<Vec<u8>> {
    let result = computer
        .exec(ExecRequest {
            command: command.into(),
            cwd: "/workspace".into(),
            timeout: Duration::from_secs(10),
        })
        .await?;
    ensure!(
        result.exit_code == 0,
        "command failed: {}",
        String::from_utf8_lossy(&result.output)
    );
    Ok(result.output)
}
#[tokio::main]
async fn main() -> Result<()> {
    let context = std::env::args()
        .nth(1)
        .context("usage: ports_smoke DOCKER_CONTEXT")?;
    let docker = Docker::new(
        "ports-smoke".into(),
        serde_json::from_value(serde_json::json!({"context":context}))?,
    )?;
    let request = format!(
        "ports-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let dir = tempfile::tempdir()?;
    let config = dir.path().join("config.yaml");
    let ports = ports::Manager::default();
    let mounts = mount::Manager::default();
    let mut jobs = tokio::task::JoinSet::new();
    let result: Result<()> = async {
        docker.create(&request).await?;
        let computer = docker.connect(&request).await?;
        jobs.spawn({
            let computer = computer.clone();
            async move { computer.exec(ExecRequest { command: "exec python3 -u - <<'PY'\nimport socketserver\nclass Echo(socketserver.BaseRequestHandler):\n def handle(self):\n  while True:\n   data=self.request.recv(65536)\n   if not data: break\n   self.request.sendall(data)\n  self.request.sendall(b'-done')\nsocketserver.ThreadingTCPServer(('127.0.0.1',3000),Echo).serve_forever()\nPY".into(), cwd: "/workspace".into(), timeout: Duration::from_secs(120) }).await }
        });
        for _ in 0..30 {
            if exec(&computer, "python3 -c 'import socket; socket.create_connection((\"127.0.0.1\",3000),1).close()'").await.is_ok() { break; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let forward = ports.forward("sandbox", &docker, &request, &config, 3000, 0).await?;
        ensure!(forward.local_address.starts_with("127.0.0.1:"), "not loopback");
        ensure!(ports.forward("sandbox", &docker, &request, &config, 3000, 0).await?.local_port == forward.local_port, "retry did not reuse listener");
        ensure!(mount::lease(&config, &request).is_err(), "forward did not block deletion");
        let mut stream = tokio::net::TcpStream::connect(&forward.local_address).await?;
        stream.write_all(b"streaming").await?;
        let mut data = [0; 9]; stream.read_exact(&mut data).await?;
        ensure!(&data == b"streaming", "bidirectional data");
        stream.shutdown().await?;
        let mut tail = Vec::new(); tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut tail)).await??;
        ensure!(tail == b"-done", "half-close lost reply: {tail:?}");
        let point = dir.path().join("workspace");
        mounts.mount("sandbox", &docker, &request, &config, &point, true).await?;
        let mut held = tokio::net::TcpStream::connect(&forward.local_address).await?;
        held.write_all(b"x").await?; let mut byte = [0]; held.read_exact(&mut byte).await?;
        ports.close().await;
        ensure!(tokio::net::TcpStream::connect(&forward.local_address).await.is_err(), "listener survived shutdown");
        let closed = tokio::time::timeout(Duration::from_secs(5), held.read(&mut byte)).await?;
        ensure!(closed.is_err() || closed? == 0, "active stream survived shutdown");
        ensure!(mounts.close().await.is_empty(), "mount cleanup failed");
        ensure!(std::fs::read_dir(&point)?.next().is_none(), "workspace remained mounted");
        // Abrupt owner drop (unwinding/cancelled session) must also close a
        // listener and revoke the guest-call-owned broker, not just normal close().
        let abrupt = ports::Manager::default();
        let active = abrupt.forward("sandbox", &docker, &request, &config, 3000, 0).await?;
        let mut abandoned = tokio::net::TcpStream::connect(&active.local_address).await?;
        abandoned.write_all(b"z").await?; abandoned.read_exact(&mut byte).await?;
        drop(abrupt);
        let ended = tokio::time::timeout(Duration::from_secs(5), abandoned.read(&mut byte)).await?;
        ensure!(ended.is_err() || ended? == 0, "owner drop left an active stream");
        ensure!(tokio::net::TcpStream::connect(&active.local_address).await.is_err(), "owner drop left a listener");
        let count = "python3 - <<'PY'\nimport glob\nn=0\nfor p in glob.glob('/proc/[0-9]*/cmdline'):\n try:\n  if any(x.startswith(b'bruh-access-') or x==b'/usr/lib/openssh/sftp-server' for x in open(p,'rb').read().split(b'\\0')): n+=1\n except OSError: pass\nprint(n)\nPY";
        let mut remaining = Vec::new();
        for _ in 0..50 {
            remaining = exec(&computer, count).await?;
            if remaining == b"0\n" { break; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        ensure!(remaining == b"0\n", "sandbox brokers/adapters survived shutdown: {:?}", String::from_utf8_lossy(&remaining));
        let _lease = mount::lease(&config, &request)?;
        println!("PASS: loopback TCP, bidirectional streaming, half-close, retries, simultaneous mount, shutdown closes listener/active stream/mount, no sandbox brokers/adapters remain.");
        Ok(())
    }.await;
    ports.close().await;
    for error in mounts.close().await {
        eprintln!("mount cleanup: {error}");
    }
    jobs.abort_all();
    while jobs.join_next().await.is_some() {}
    docker.delete(&request).await?;
    result
}
