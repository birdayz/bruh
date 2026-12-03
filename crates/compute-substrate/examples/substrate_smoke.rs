//! Opt-in live acceptance check. Never runs in cargo test; requires a deployment.
use anyhow::{Context, Result, ensure};
use bruh_compute::Provider;
use bruh_compute_substrate::{Config, Substrate};
use bruh_core::computer::{Computer, ExecRequest};
use std::{
    path::Path,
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
    let path = std::env::args()
        .nth(1)
        .context("usage: substrate_smoke /absolute/config.json")?;
    let config: Config = serde_json::from_slice(&tokio::fs::read(path).await?)?;
    ensure!(
        config.snapshot.is_none(),
        "smoke requires a template without an origin override"
    );
    let connected_snapshots = config.connected_snapshots;
    let provider = Substrate::new("substrate-smoke".into(), config)?;
    provider.check().await?;
    let suffix = format!(
        "{:x}-{:x}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
        std::process::id()
    );
    let source = format!("source-{suffix}");
    let a = format!("a-{suffix}");
    let b = format!("b-{suffix}");
    let name = format!("base-{suffix}");
    eprintln!("Disposable provider=substrate-smoke requests={source},{a},{b}; tag={name}");
    let result: Result<()> = async {
        let instance = provider.create(&source).await?;
        eprintln!("Source: {}", instance.id);
        let computer = provider.connect(&source).await?;
        let bytes: Vec<u8> = (0..200_000).map(|n| (n % 251) as u8).collect();
        computer.write(Path::new("/workspace/payload"), &bytes).await?;
        ensure!(computer.read(Path::new("/workspace/payload")).await? == bytes, "file roundtrip failed");
        exec(&computer, "printf base > marker; ln -s marker link; printf rootfs > /home/sandbox/root-marker").await?;
        let retained = if connected_snapshots {
            let runner = computer.clone();
            let mut jobs = tokio::task::JoinSet::new();
            jobs.spawn(async move {
                exec(&runner, "printf ready > busy-ready; while [ ! -f busy-release ]; do sleep 0.05; done; printf survived").await
            });
            tokio::time::timeout(Duration::from_secs(10), async {
                while computer.read(Path::new("/workspace/busy-ready")).await.is_err() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.context("busy command did not start")?;
            ensure!(provider.snapshot(&source, &format!("busy-{suffix}")).await.is_err(), "captured an active command");
            computer.write(Path::new("/workspace/busy-release"), b"").await?;
            let output = jobs.join_next().await.context("missing busy command")???;
            ensure!(output == b"survived", "snapshot cancelled the active command");
            eprintln!("Busy snapshot refused without cancelling work; retaining connected computer handle");
            Some(computer)
        } else {
            drop(computer);
            // Let the gateway and guest observe the closed session.
            tokio::time::sleep(Duration::from_secs(2)).await;
            None
        };
        let snapshot = provider.snapshot(&source, &name).await?;
        eprintln!("Snapshot: {}", snapshot.id);
        ensure!(provider.snapshot(&source, &name).await? == snapshot, "retry recaptured state");
        ensure!(provider.inspect(&source).await?.context("source disappeared")?.state == "running", "source did not resume");
        let source_computer = match retained {
            Some(computer) => computer,
            None => provider.connect(&source).await?,
        };
        exec(&source_computer, "printf changed-source > marker").await?;
        drop(source_computer);
        provider.create_from_snapshot(&a, &snapshot.id).await?;
        provider.create_from_snapshot(&b, &snapshot.id).await?;
        let ca = provider.connect(&a).await?;
        let cb = provider.connect(&b).await?;
        let verify = "test \"$(cat marker)\" = base; test \"$(readlink link)\" = marker; test \"$(cat /home/sandbox/root-marker)\" = rootfs";
        exec(&ca, verify).await?;
        exec(&cb, verify).await?;
        ensure!(cb.read(Path::new("/workspace/payload")).await? == bytes, "clone lost payload");
        exec(&ca, "printf clone-change > marker; rm payload").await?;
        exec(&cb, verify).await?;
        ensure!(cb.read(Path::new("/workspace/payload")).await? == bytes, "clones share writable state");
        drop(ca);
        drop(cb);
        ensure!(provider.delete_snapshot(&snapshot.id).await.is_err(), "deleted a borrowed snapshot");
        Ok(())
    }.await;
    // Try every cleanup even when a preceding verification/delete failed.
    let mut errors = Vec::new();
    for request in [&a, &b, &source] {
        if let Err(error) = provider.delete(request).await {
            errors.push(format!("{request}: {error:#}"));
        }
    }
    match provider.list_snapshots().await {
        Ok(snapshots) => {
            for snapshot in snapshots
                .into_iter()
                .filter(|s| s.source_request_id == source)
            {
                if let Err(error) = provider.delete_snapshot(&snapshot.id).await {
                    errors.push(format!("{}: {error:#}", snapshot.id));
                }
            }
        }
        Err(error) => errors.push(format!(
            "snapshot inventory/recovery required for {name}: {error:#}"
        )),
    }
    if !errors.is_empty() {
        eprintln!(
            "Cleanup incomplete; recover explicitly:\n{}",
            errors.join("\n")
        );
    }
    result?;
    ensure!(
        errors.is_empty(),
        "smoke passed, but cleanup was incomplete"
    );
    println!(
        "Substrate lifecycle, network execution, snapshots and independent clones verified; disposable resources removed."
    );
    Ok(())
}
