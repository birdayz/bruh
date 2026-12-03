//! Opt-in privileged live smoke for DinD snapshots, never cargo test.
//!
//! A DinD snapshot captures the sandbox — workspace, home, installed files —
//! and deliberately not the nested Docker state, which lives on its own volume.
//! This proves both halves against a real daemon, plus that snapshotting does
//! not disturb a source whose nested containers are running, and that clones
//! of clones work. Creates and deletes only disposable owned resources.
use anyhow::{Context, Result, ensure};
use bruh_compute_docker::{Provider, docker::Docker};
use bruh_core::computer::{Computer, ExecRequest};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

async fn exec(computer: &Arc<dyn Computer>, command: &str) -> Result<String> {
    let result = computer
        .exec(ExecRequest {
            command: format!("set -eu\n{command}"),
            cwd: "/workspace".into(),
            timeout: Duration::from_secs(240),
        })
        .await?;
    let output = String::from_utf8_lossy(&result.output).into_owned();
    ensure!(result.exit_code == 0, "nested command failed: {output}");
    Ok(output)
}

/// Start Postgres in the nested daemon and prove it answers a query and is
/// reachable on a loopback-published port, as testcontainers would use it.
const POSTGRES: &str = "docker run -d --name pg -e POSTGRES_PASSWORD=disposable -p 127.0.0.1::5432 postgres:16-alpine >/dev/null
for i in $(seq 1 200); do docker exec pg psql -U postgres -tAc 'select 1' >/dev/null 2>&1 && break; sleep .2; done
docker exec pg psql -U postgres -tAc 'select 40 + 2'
port=$(docker port pg 5432/tcp); export PG_PORT=${port##*:}
python3 -c 'import os,socket; socket.create_connection((\"127.0.0.1\",int(os.environ[\"PG_PORT\"])),5).close()'";

#[tokio::main]
async fn main() -> Result<()> {
    let context = std::env::args()
        .nth(1)
        .context("usage: dind_snapshot_smoke DOCKER_CONTEXT")?;
    let config = serde_json::json!({
        "context":context,"image":"bruh-sandbox-dind:dev","privileged":true,"dind":true,
        "filesystem":{"type":"image"},"memory_bytes":4294967296u64,"pids_limit":2048,
    });
    let docker = Docker::new(
        "dind-snapshot-smoke".into(),
        serde_json::from_value(config)?,
    )?;
    let plain = Docker::new(
        "dind-snapshot-smoke".into(),
        serde_json::from_value(
            serde_json::json!({"context":context,"filesystem":{"type":"image"}}),
        )?,
    )?;
    let suffix = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let source = format!("dsrc-{suffix}");
    let clone = format!("dclone-{suffix}");
    let grandchild = format!("dgrand-{suffix}");
    let refused = format!("dplain-{suffix}");
    let mut snapshots = Vec::new();
    let result: Result<()> = async {
        ensure!(docker.capabilities().snapshot && docker.capabilities().create_from_snapshot, "DinD snapshot capabilities missing");
        docker.create(&source).await?;
        let computer = docker.connect(&source).await?;
        exec(&computer, "printf captured > marker; mkdir -p tree; printf nested > tree/file; printf home > /home/sandbox/marker
docker pull -q alpine:3.20 >/dev/null
printf 'FROM alpine:3.20\\nRUN echo built > /built\\n' > Dockerfile; docker build -q -t inner-built . >/dev/null").await?;
        let first = exec(&computer, POSTGRES).await?;
        ensure!(first.contains("42"), "source Postgres: {first}");

        // Snapshot while the nested Postgres runs: the source must come back
        // with its nested daemon, containers and images intact.
        let snapshot = docker.snapshot(&source, &format!("base-{suffix}")).await?;
        snapshots.push(snapshot.id.clone());
        ensure!(docker.inspect(&source).await?.context("source missing")?.state == "running", "source not resumed");
        let after = exec(&computer, "docker exec pg psql -U postgres -tAc 'select 43'; docker image inspect inner-built >/dev/null && echo images-kept").await?;
        ensure!(after.contains("43") && after.contains("images-kept"), "source disturbed by snapshot: {after}");
        drop(computer);

        // The clone has the sandbox's files and none of its nested Docker.
        docker.create_from_snapshot(&clone, &snapshot.id).await?;
        let computer = docker.connect(&clone).await?;
        let state = exec(&computer, "cat marker tree/file /home/sandbox/marker; echo; echo images=$(docker images -q | wc -l) containers=$(docker ps -aq | wc -l)").await?;
        ensure!(state.contains("capturednestedhome"), "sandbox files not captured: {state}");
        ensure!(state.contains("images=0 containers=0"), "nested Docker state leaked into the clone: {state}");
        // ... and a working nested daemon to start again with.
        let fresh = exec(&computer, POSTGRES).await?;
        ensure!(fresh.contains("42"), "clone Postgres: {fresh}");
        exec(&computer, "printf generation-two > marker").await?;
        drop(computer);

        // The source is untouched by its clone's nested work.
        let computer = docker.connect(&source).await?;
        let source_state = exec(&computer, "cat marker; echo; docker ps -q --filter name=pg | wc -l").await?;
        ensure!(source_state.starts_with("captured") && source_state.trim_end().ends_with('1'), "source changed by clone: {source_state}");
        drop(computer);

        // A snapshot of the clone, which is itself built from a snapshot.
        let second = docker.snapshot(&clone, &format!("second-{suffix}")).await?;
        snapshots.push(second.id.clone());
        docker.create_from_snapshot(&grandchild, &second.id).await?;
        let computer = docker.connect(&grandchild).await?;
        let grand = exec(&computer, "cat marker; echo; docker images -q | wc -l").await?;
        ensure!(grand.starts_with("generation-two") && grand.trim_end().ends_with('0'), "second generation: {grand}");
        let third = exec(&computer, POSTGRES).await?;
        ensure!(third.contains("42"), "grandchild Postgres: {third}");
        drop(computer);

        // A DinD snapshot cannot be used to make an ordinary sandbox.
        ensure!(plain.create_from_snapshot(&refused, &snapshot.id).await.is_err(), "ordinary sandbox accepted a DinD snapshot");
        Ok(())
    }
    .await;
    if result.is_err() {
        for request in [&source, &clone, &grandchild] {
            let _ = tokio::process::Command::new("docker")
                .args([
                    "--context",
                    &context,
                    "container",
                    "logs",
                    "--tail",
                    "40",
                    &format!("bruh-{request}"),
                ])
                .status()
                .await;
        }
    }
    let mut cleanup = Vec::new();
    for request in [&grandchild, &clone, &source] {
        if let Err(error) = docker.delete(request).await {
            cleanup.push(format!("{request}: {error:#}"));
        }
    }
    let _ = plain.delete(&refused).await;
    for id in snapshots.iter().rev() {
        if let Err(error) = docker.delete_snapshot(id).await {
            cleanup.push(format!("snapshot {id}: {error:#}"));
        }
    }
    for request in [&source, &clone, &grandchild] {
        let volume = format!("bruh-{request}-docker-data");
        let output = tokio::process::Command::new("docker")
            .args(["--context", &context, "volume", "inspect", &volume])
            .output()
            .await?;
        if output.status.success() {
            cleanup.push(format!("{volume} survived deletion"));
        }
    }
    result?;
    ensure!(cleanup.is_empty(), "cleanup failed: {cleanup:?}");
    println!(
        "PASS: DinD snapshot captured workspace and home but no nested images or containers; source kept its running nested Postgres and images through the snapshot; clone and second-generation clone got working empty nested daemons (Postgres, query, loopback port); an ordinary sandbox refused the DinD snapshot; all sandboxes, snapshots and Docker-data volumes reclaimed."
    );
    Ok(())
}
