//! Opt-in live SSHFS verification, never run by the offline test suite.
use anyhow::{Context, Result, ensure};
use bruh_compute_docker::{Provider, docker::Docker, mount::Manager};
use bruh_core::computer::ExecRequest;
use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[tokio::main]
async fn main() -> Result<()> {
    let context = std::env::args()
        .nth(1)
        .context("usage: mount_smoke DOCKER_CONTEXT")?;
    let docker = Docker::new(
        "mount-smoke".into(),
        serde_json::from_value(serde_json::json!({"context":context}))?,
    )?;
    let request = format!(
        "mount-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let directory = tempfile::tempdir()?;
    let point = directory.path().join("workspace");
    let config = directory.path().join("config.yaml");
    let mounts = Manager::default();
    let result: Result<()> = async {
        docker.create(&request).await?;
        let computer = docker.connect(&request).await?;
        computer.write(Path::new("/workspace/probe"), b"sandbox data").await?;
        let entry = mounts.mount("sandbox", &docker, &request, &config, &point, true).await?;
        ensure!(entry.state == "mounted", "mount not ready");
        ensure!(std::fs::read(point.join("probe"))? == b"sandbox data", "read roundtrip");
        ensure!(std::fs::write(point.join("forbidden"), b"no").is_err(), "read-only mount accepted a write");
        ensure!(bruh_compute_docker::mount::lease(&config, &request).is_err(), "mount lease not held");
        mounts.unmount("sandbox").await?;
        mounts.mount("sandbox", &docker, &request, &config, &point, false).await?;
        std::fs::write(point.join("probe"), b"host data")?;
        ensure!(computer.read(Path::new("/workspace/probe")).await? == b"host data", "write roundtrip");
        let held = std::fs::File::open(point.join("probe"))?;
        ensure!(mounts.unmount("sandbox").await.is_err(), "busy mount unmounted");
        ensure!(mounts.entries().await[0].state == "mounted", "busy unmount killed mount");
        drop(held);
        let output = computer.exec(ExecRequest { command: "set -e; ln -s /etc/passwd escape; mkdir repo; cd repo; git init -q; git config user.name smoke; git config user.email smoke@example.invalid; printf 'hello\\n' > file; git add file; git commit -qm initial".into(), cwd: "/workspace".into(), timeout: Duration::from_secs(20) }).await?;
        ensure!(output.exit_code == 0, "sandbox Git init failed: {}", String::from_utf8_lossy(&output.output));
        ensure!(std::fs::read(point.join("escape")).is_err(), "escaping symlink exposed to host");
        let remote = directory.path().join("remote.git");
        async fn git(path: &Path, args: &[&str]) -> Result<()> {
            let out = tokio::process::Command::new("git").env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "-c", "maintenance.auto=false"])
                .current_dir(path).args(args).output().await?;
            ensure!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr)); Ok(())
        }
        git(directory.path(), &["init", "--bare", remote.to_str().unwrap()]).await?;
        git(&point.join("repo"), &["gc"]).await?;
        git(&point.join("repo"), &["fsck", "--full"]).await?;
        git(&point.join("repo"), &["push", remote.to_str().unwrap(), "HEAD:refs/heads/main"]).await?;
        git(&remote, &["fsck", "--full"]).await?;
        mounts.unmount("sandbox").await?;
        ensure!(mounts.entries().await.is_empty(), "mount record survived unmount");
        let _lease = bruh_compute_docker::mount::lease(&config, &request)?;
        println!("PASS: RO/RW, transport, deletion lease, busy-unmount safety, symlink containment, Git gc/fsck and host push to a disposable bare remote.");
        Ok(())
    }.await;
    for error in mounts.close().await {
        eprintln!("mount cleanup: {error}");
    }
    docker
        .delete(&request)
        .await
        .with_context(|| format!("cleanup sandbox {request}"))?;
    result
}
