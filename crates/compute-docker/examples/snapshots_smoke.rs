//! Opt-in live verification using disposable sandboxes/images, never cargo test.
use anyhow::{Context, Result, ensure};
use bruh_compute_docker::{Provider, docker::Docker};
use bruh_core::computer::{Computer, ExecRequest};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

async fn exec(computer: &Arc<dyn Computer>, command: &str) -> Result<Vec<u8>> {
    let out = computer
        .exec(ExecRequest {
            command: format!("set -eu\n{command}"),
            cwd: "/workspace".into(),
            timeout: Duration::from_secs(20),
        })
        .await?;
    ensure!(
        out.exit_code == 0,
        "command failed: {}",
        String::from_utf8_lossy(&out.output)
    );
    Ok(out.output)
}

#[tokio::main]
async fn main() -> Result<()> {
    let context = std::env::args()
        .nth(1)
        .context("usage: snapshots_smoke DOCKER_CONTEXT")?;
    let docker = Docker::new(
        "snapshots-smoke".into(),
        serde_json::from_value(serde_json::json!({
            "context":context,"filesystem":{"type":"image"}
        }))?,
    )?;
    let suffix = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let source = format!("snapshot-source-{suffix}");
    let a = format!("snapshot-a-{suffix}");
    let b = format!("snapshot-b-{suffix}");
    let base = format!("base-{suffix}");
    let stopped = format!("stopped-{suffix}");
    let result: Result<()> = async {
        docker.create(&source).await?;
        let computer = docker.connect(&source).await?;
        exec(&computer, "printf base > marker; printf home > /home/sandbox/marker; ln -s marker link; mkdir tree; printf nested > tree/file; python3 -c 'open(\"large\",\"wb\").write(b\"x\"*(8*1024*1024))'").await?;
        drop(computer);
        let snapshot = docker.snapshot(&source, &base).await?;
        ensure!(docker.snapshot(&source, &base).await? == snapshot, "retry recaptured image");
        ensure!(docker.inspect(&source).await?.context("source missing")?.state == "running", "source not resumed");
        ensure!(docker.list_snapshots().await?.iter().any(|s| s == &snapshot), "snapshot not discoverable");
        let computer = docker.connect(&source).await?;
        exec(&computer, "printf source-change > marker").await?;
        drop(computer);
        docker.create_from_snapshot(&a, &snapshot.id).await?;
        docker.create_from_snapshot(&b, &snapshot.id).await?;
        let ca = docker.connect(&a).await?;
        let cb = docker.connect(&b).await?;
        let verify = "test \"$(cat marker)\" = base; test \"$(cat /home/sandbox/marker)\" = home; test \"$(readlink link)\" = marker; test \"$(cat tree/file)\" = nested; test \"$(id -u):$(id -g)\" = 1000:1000; grep -Eq '^CapEff:[[:space:]]+0000000000000000$' /proc/self/status; grep -Eq '^NoNewPrivs:[[:space:]]+1$' /proc/self/status; python3 -c 'assert open(\"large\",\"rb\").read()==b\"x\"*(8*1024*1024)'";
        exec(&ca, verify).await?;
        exec(&cb, verify).await?;
        exec(&ca, "printf clone-change > marker; rm tree/file; printf changed > /home/sandbox/marker; python3 -c 'f=open(\"large\",\"r+b\"); f.write(b\"y\"); f.close()'").await?;
        exec(&cb, verify).await?;
        let computer = docker.connect(&source).await?;
        ensure!(exec(&computer, "cat marker").await? == b"source-change", "clone mutated source");
        drop(computer);
        drop(ca);
        drop(cb);
        ensure!(docker.delete_snapshot(&snapshot.id).await.is_err(), "deleted an in-use image");
        // Also exercise a stopped source: capturing must not start it.
        let status = tokio::process::Command::new("docker").args(["--context", &context, "container", "stop", &format!("bruh-{source}")]).status().await?;
        ensure!(status.success(), "stop failed");
        docker.snapshot(&source, &stopped).await?;
        ensure!(docker.inspect(&source).await?.context("source missing")?.state == "exited", "stopped snapshot restarted source");
        docker.delete(&source).await?;
        ensure!(docker.list_snapshots().await?.iter().any(|s| s.id == snapshot.id), "source deletion deleted snapshot");
        Ok(())
    }.await;
    // Attempt every cleanup, even if verification or an earlier cleanup failed.
    let mut cleanup = Vec::new();
    for request in [&a, &b, &source] {
        if let Err(error) = docker.delete(request).await {
            cleanup.push(format!("{request}: {error:#}"));
        }
    }
    match docker.list_snapshots().await {
        Ok(snapshots) => {
            for snapshot in snapshots
                .into_iter()
                .filter(|s| s.source_request_id == source)
            {
                if let Err(error) = docker.delete_snapshot(&snapshot.id).await {
                    cleanup.push(format!("{}: {error:#}", snapshot.id));
                }
            }
        }
        Err(error) => cleanup.push(format!("snapshot inventory: {error:#}")),
    }
    for error in &cleanup {
        eprintln!("cleanup: {error}");
    }
    result?;
    ensure!(cleanup.is_empty(), "disposable snapshot cleanup failed");
    println!(
        "PASS: live disk capture, immutable retries, independent CoW clones, home/workspace/symlinks, hardening, in-use deletion refusal, stopped capture, source/snapshot lifetimes and cleanup."
    );
    Ok(())
}
