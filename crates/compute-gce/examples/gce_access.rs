//! Opt-in live check of workspace mounts and port forwards against a real GCP
//! project; creates and deletes one billable VM. Never run by cargo test.
//!
//! `cargo run -p bruh-compute-gce --example gce_access -- CONFIG.json`, CONFIG.json being one
//! provider's `gce` config. Prints `PASS|FAIL <seconds> <label>`; the VM is deleted even after a failure.
use anyhow::{Context, Result, ensure};
use bruh_compute::Provider;
use bruh_compute_gce::{Config, Gce, access};
use bruh_core::computer::{Computer, ExecRequest};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn timed<T>(label: &str, future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    let start = Instant::now();
    let value = future.await;
    println!(
        "{} {:6.1}s {label}",
        if value.is_ok() { "PASS" } else { "FAIL" },
        start.elapsed().as_secs_f64()
    );
    value
}

async fn exec(computer: &Arc<dyn Computer>, command: &str) -> Result<String> {
    let out = computer
        .exec(ExecRequest {
            command: command.into(),
            cwd: "/workspace".into(),
            timeout: Duration::from_secs(30),
        })
        .await?;
    let text = String::from_utf8_lossy(&out.output).into_owned();
    ensure!(out.exit_code == 0, "command failed: {text}");
    Ok(text)
}

fn unleased() -> Result<access::Guard> {
    Ok(Box::new(()))
}

async fn get(port: u16) -> Result<String> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    stream
        .write_all(b"GET /from-controller.txt HTTP/1.0\r\n\r\n")
        .await?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await?;
    Ok(reply)
}

async fn run(gce: &Gce, request: &str, view: &std::path::Path) -> Result<()> {
    let mounts = access::Mounts::default();
    let forwards = access::Forwards::default();
    timed("create", gce.create(request)).await?;
    let computer = timed("connect", gce.connect(request)).await?;
    print!(
        "{}",
        exec(&computer, "ls -l /usr/lib/openssh/sftp-server").await?
    );
    let mount = timed(
        "mount rw",
        mounts.mount("vm", gce, request, view, false, unleased),
    )
    .await?;
    ensure!(mount.state == "mounted", "{mount:?}");
    let checked = async {
        std::fs::write(view.join("from-controller.txt"), "written through sshfs\n")?;
        let text = exec(&computer, "cat /workspace/from-controller.txt").await?;
        ensure!(text == "written through sshfs\n", "read back {text:?}");
        exec(&computer, "echo from-vm > /workspace/from-vm.txt").await?;
        ensure!(std::fs::read_to_string(view.join("from-vm.txt"))? == "from-vm\n");
        Ok(())
    };
    timed("write locally, read in the VM (and back)", checked).await?;
    exec(&computer, "setsid nohup python3 -m http.server 8000 --bind 127.0.0.1 >/dev/null 2>&1 < /dev/null & sleep 1").await?;
    let forward = timed(
        "forward_port 8000",
        forwards.forward("vm", gce, request, 8000, 0, unleased),
    )
    .await?;
    let fetched = async {
        let reply = get(forward.local_port).await?;
        ensure!(
            reply.starts_with("HTTP/1.0 200") && reply.ends_with("written through sshfs\n"),
            "{reply}"
        );
        Ok(())
    };
    timed("GET through the forward (server on 127.0.0.1)", fetched).await?;
    exec(
        &computer,
        "setsid nohup python3 -m http.server 8001 --bind ::1 >/dev/null 2>&1 < /dev/null & sleep 1",
    )
    .await?;
    let v6 = timed(
        "forward_port 8001",
        forwards.forward("vm", gce, request, 8001, 0, unleased),
    )
    .await?;
    let fetched = async {
        let reply = get(v6.local_port).await?;
        ensure!(
            reply.starts_with("HTTP/1.0 200") && reply.ends_with("written through sshfs\n"),
            "{reply}"
        );
        Ok(())
    };
    timed("GET through the forward (server on ::1 only)", fetched).await?;
    timed("unforward 8001", forwards.unforward("vm", v6.local_port)).await?;
    timed("unforward", forwards.unforward("vm", forward.local_port)).await?;
    ensure!(
        tokio::net::TcpStream::connect(("127.0.0.1", forward.local_port))
            .await
            .is_err(),
        "still listening"
    );
    timed("unmount", mounts.unmount("vm")).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .context("usage: gce_access CONFIG.json")?;
    let config: Config = serde_json::from_slice(&std::fs::read(&path)?)?;
    let gce = Gce::new("gce-access-smoke".into(), config)?;
    let request = uuid::Uuid::new_v4().to_string();
    let dir = tempfile::tempdir()?;
    let view = dir.path().join("view");
    let result = run(&gce, &request, &view).await;
    if bruh_sandbox_api::mount::mounted(&view)?.is_some() {
        let _ = bruh_sandbox_api::mount::unmount(&view).await;
    }
    let deleted = timed("delete", gce.delete(&request)).await;
    result.and(deleted)
}
