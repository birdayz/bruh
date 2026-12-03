//! Opt-in live verification against a real GCP project; creates and deletes
//! billable VMs, disks and snapshots. Never run by cargo test.
//!
//! GCE_PROJECT, GCE_ZONE, GCE_IMAGE, GCE_SSH_KEY (absolute private key path, `.pub` beside it)
//! are required. Optional: GCE_MACHINE_TYPE, GCE_NETWORK (default bruh-sandboxes, created when
//! absent), GCE_SUBNETWORK, GCE_SUBNET_RANGE, GCE_SSH_SOURCE_RANGES (comma-separated), GCE_IAP=1,
//! GCE_EXTERNAL_IP=0, GCE_SPOT=0, GCE_SNAPSHOT_LOCATION, GCE_PROMOTION=eager|on_delete,
//! GCE_CREDENTIALS=application_default|gcloud|metadata|<key file>.
//!
//! Steps print as `PASS|FAIL <seconds> <label>`; every resource is deleted even after a failure.
use anyhow::{Context, Result, ensure};
use bruh_compute::{MutationContext, Provider};
use bruh_compute_gce::{Config, Credentials, Gce, SnapshotPromotion};
use bruh_core::computer::{Computer, ExecRequest};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn env(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("set {name}"))
}

fn flag(name: &str, default: bool) -> bool {
    std::env::var(name).map_or(default, |v| matches!(v.as_str(), "1" | "true" | "yes"))
}

async fn exec(computer: &Arc<dyn Computer>, command: &str) -> Result<String> {
    let out = computer
        .exec(ExecRequest {
            command: format!("set -eu\n{command}"),
            cwd: "/workspace".into(),
            timeout: Duration::from_secs(30),
        })
        .await?;
    let text = String::from_utf8_lossy(&out.output).into_owned();
    ensure!(out.exit_code == 0, "command failed: {text}");
    Ok(text)
}

type Steps = std::sync::Mutex<Vec<(String, f64, bool)>>;

async fn timed<T>(
    steps: &Steps,
    label: &str,
    future: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let start = Instant::now();
    let value = future.await;
    let secs = start.elapsed().as_secs_f64();
    let ok = value.is_ok();
    println!("{} {secs:6.1}s {label}", if ok { "PASS" } else { "FAIL" });
    steps.lock().unwrap().push((label.to_string(), secs, ok));
    value
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[tokio::main]
async fn main() -> Result<()> {
    let credentials = match std::env::var("GCE_CREDENTIALS").as_deref() {
        Ok("metadata") => Credentials::Metadata,
        Ok("gcloud") => Credentials::Gcloud,
        Ok("application_default") | Err(_) => Credentials::ApplicationDefault,
        Ok(path) => Credentials::ServiceAccountFile { path: path.into() },
    };
    let promotion = match std::env::var("GCE_PROMOTION").as_deref() {
        Ok("eager") => SnapshotPromotion::Eager,
        _ => SnapshotPromotion::OnDelete,
    };
    let config = Config {
        project: env("GCE_PROJECT")?,
        zone: env("GCE_ZONE")?,
        machine_type: std::env::var("GCE_MACHINE_TYPE").unwrap_or_else(|_| "e2-small".into()),
        image: env("GCE_IMAGE")?,
        disk_type: "pd-balanced".into(),
        disk_bytes: None,
        network: std::env::var("GCE_NETWORK").unwrap_or_else(|_| "bruh-sandboxes".into()),
        subnetwork: std::env::var("GCE_SUBNETWORK").ok(),
        subnet_range: std::env::var("GCE_SUBNET_RANGE").unwrap_or_else(|_| "10.210.0.0/24".into()),
        ssh_source_ranges: std::env::var("GCE_SSH_SOURCE_RANGES")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        external_ip: flag("GCE_EXTERNAL_IP", true),
        iap: flag("GCE_IAP", false),
        spot: flag("GCE_SPOT", true),
        spot_termination_action: Default::default(),
        max_run_duration_secs: Some(3600),
        nested_virtualization: false,
        service_account: None,
        network_tags: vec![],
        ssh_user: "bruh".into(),
        ssh_private_key_file: env("GCE_SSH_KEY")?.into(),
        credentials,
        snapshot_storage_location: std::env::var("GCE_SNAPSHOT_LOCATION").ok(),
        snapshot_promotion: promotion,
        cpu_millis: None,
        memory_bytes: None,
        timeout_secs: 600,
        description: None,
        snapshot: None,
    };
    let gce = Gce::new("gce-smoke".into(), config)?;
    let steps = Steps::default();
    let s = &steps;
    let source = uuid();
    let clone_a = uuid();
    let clone_b = uuid();
    let restored = uuid();
    let name = format!("smoke-{}", &source[..8]);
    let mut snapshot_id = None;

    let result: Result<()> = async {
        println!("check: {}", timed(s, "check", gce.check()).await?);
        let caps = gce.capabilities();
        let lifecycle = gce.lifecycle_capabilities();
        ensure!(
            caps.snapshot
                && caps.snapshot_connected
                && caps.create_from_snapshot
                && caps.delete_snapshot
                && caps.list_snapshots,
            "snapshot capabilities missing: {caps:?}"
        );
        ensure!(
            lifecycle.pause
                && lifecycle.start
                && lifecycle.suspend_filesystem
                && lifecycle.operations,
            "lifecycle capabilities missing: {lifecycle:?}"
        );

        timed(s, "create source", gce.create(&source)).await?;
        let computer = timed(
            s,
            "connect source (boot to guest ready)",
            gce.connect(&source),
        )
        .await?;
        timed(s, "exec: write marker", async {
            exec(
                &computer,
                "printf base > marker; mkdir tree; printf nested > tree/file",
            )
            .await?;
            ensure!(
                exec(&computer, "cat marker").await? == "base",
                "marker mismatch"
            );
            ensure!(
                exec(&computer, "id -un").await?.trim() == "bruh",
                "unexpected user"
            );
            Ok(())
        })
        .await?;
        drop(computer);

        let state = gce
            .inspect_lifecycle(&source)
            .await?
            .context("lifecycle missing")?;
        println!("lifecycle(source): {state}");
        ensure!(state["status"] == "running", "source not running: {state}");

        let snapshot = timed(s, "snapshot (instant)", gce.snapshot(&source, &name)).await?;
        snapshot_id = Some(snapshot.id.clone());
        let again = timed(
            s,
            "snapshot retry (idempotent)",
            gce.snapshot(&source, &name),
        )
        .await?;
        ensure!(again == snapshot, "retry recaptured");
        ensure!(
            gce.list_snapshots()
                .await?
                .iter()
                .any(|x| x.id == snapshot.id),
            "snapshot not listed"
        );
        let residency = gce
            .inspect_snapshot(&snapshot.id)
            .await?
            .context("snapshot not inspectable")?;
        println!("residency after capture: {residency}");
        if promotion == SnapshotPromotion::OnDelete {
            ensure!(
                residency["residency"] == "local",
                "on_delete must keep only the instant snapshot: {residency}"
            );
        }
        ensure!(
            gce.inspect(&source).await?.context("source missing")?.state == "running",
            "source not running"
        );

        let computer = gce.connect(&source).await?;
        exec(&computer, "printf source-change > marker").await?;
        drop(computer);

        timed(
            s,
            "create_from_snapshot clone a (instant)",
            gce.create_from_snapshot(&clone_a, &snapshot.id),
        )
        .await?;
        let ca = timed(s, "connect clone a", gce.connect(&clone_a)).await?;
        timed(s, "verify clone a data", async {
            ensure!(
                exec(&ca, "cat marker").await? == "base",
                "clone a lacks snapshot data"
            );
            ensure!(
                exec(&ca, "cat tree/file").await? == "nested",
                "clone a lacks tree"
            );
            exec(&ca, "printf clone-change > marker; sync").await?;
            Ok(())
        })
        .await?;
        drop(ca);

        timed(
            s,
            "lifecycle: inspect, stop, operation lookup, start, reconnect",
            async {
                let before = gce
                    .inspect_lifecycle(&clone_a)
                    .await?
                    .context("clone lifecycle missing")?;
                let revision = before["revision"].as_u64().context("no revision")?;
                let stale = MutationContext {
                    operation_id: uuid(),
                    expected_revision: Some(revision + 7),
                };
                ensure!(
                    gce.suspend_filesystem(&clone_a, &stale).await.is_err(),
                    "stale revision was accepted"
                );
                let stop_id = uuid();
                let stopped = gce
                    .suspend_filesystem(
                        &clone_a,
                        &MutationContext {
                            operation_id: stop_id.clone(),
                            expected_revision: Some(revision),
                        },
                    )
                    .await?;
                println!("stop operation: {}", serde_json::to_string(&stopped)?);
                ensure!(
                    stopped.state == "completed",
                    "stop not completed: {stopped:?}"
                );
                let after = gce
                    .inspect_lifecycle(&clone_a)
                    .await?
                    .context("clone lifecycle missing")?;
                ensure!(
                    after["revision"].as_u64() == Some(revision + 1),
                    "revision did not advance: {after}"
                );
                ensure!(
                    matches!(after["status"].as_str(), Some("terminated" | "stopped")),
                    "not stopped: {after}"
                );
                ensure!(
                    gce.connect(&clone_a).await.is_err(),
                    "connect must not start a stopped VM"
                );
                let found = gce
                    .operation(&stop_id)
                    .await?
                    .context("operation lookup found nothing")?;
                ensure!(found.state == "completed", "operation lookup: {found:?}");
                let again = gce
                    .suspend_filesystem(
                        &clone_a,
                        &MutationContext {
                            operation_id: stop_id.clone(),
                            expected_revision: Some(revision),
                        },
                    )
                    .await?;
                ensure!(
                    again.state == "completed",
                    "retry of the same operation: {again:?}"
                );
                let start_id = uuid();
                let started = gce
                    .start(
                        &clone_a,
                        &MutationContext {
                            operation_id: start_id.clone(),
                            expected_revision: Some(revision + 1),
                        },
                    )
                    .await?;
                ensure!(
                    started.state == "completed",
                    "start not completed: {started:?}"
                );
                let ca = gce.connect(&clone_a).await?;
                ensure!(
                    exec(&ca, "cat marker").await? == "clone-change",
                    "disk lost across stop/start"
                );
                ensure!(
                    gce.operation(&start_id).await?.is_some(),
                    "start operation not found"
                );
                Ok(())
            },
        )
        .await?;

        timed(
            s,
            "create_from_snapshot clone b (instant)",
            gce.create_from_snapshot(&clone_b, &snapshot.id),
        )
        .await?;
        let cb = gce.connect(&clone_b).await?;
        ensure!(
            exec(&cb, "cat marker").await? == "base",
            "clone b saw clone a's write"
        );
        drop(cb);
        let source_computer = gce.connect(&source).await?;
        ensure!(
            exec(&source_computer, "cat marker").await? == "source-change",
            "clone mutated source"
        );
        drop(source_computer);

        timed(s, "delete clone a", gce.delete(&clone_a)).await?;
        timed(s, "delete clone b", gce.delete(&clone_b)).await?;
        timed(s, "delete source (promotes snapshot)", gce.delete(&source)).await?;
        ensure!(gce.inspect(&source).await?.is_none(), "source still exists");
        ensure!(
            gce.list_snapshots()
                .await?
                .iter()
                .any(|x| x.id == snapshot.id),
            "source deletion removed the snapshot"
        );
        let residency = gce
            .inspect_snapshot(&snapshot.id)
            .await?
            .context("snapshot vanished")?;
        println!("residency after source delete: {residency}");
        ensure!(
            residency["standard"]["status"] == "READY",
            "no durable copy after source delete: {residency}"
        );

        timed(
            s,
            "create_from_snapshot after source gone (standard path)",
            gce.create_from_snapshot(&restored, &snapshot.id),
        )
        .await?;
        let cb = timed(s, "connect restored clone", gce.connect(&restored)).await?;
        ensure!(
            exec(&cb, "cat marker").await? == "base",
            "restored clone lacks snapshot data"
        );
        drop(cb);
        timed(s, "delete restored clone", gce.delete(&restored)).await?;
        timed(s, "delete_snapshot", gce.delete_snapshot(&snapshot.id)).await?;
        snapshot_id = None;
        ensure!(
            !gce.list_snapshots()
                .await?
                .iter()
                .any(|x| x.id == snapshot.id),
            "snapshot still listed"
        );
        Ok(())
    }
    .await;

    let mut cleanup = Vec::new();
    for request in [&clone_a, &clone_b, &restored, &source] {
        if let Err(error) = gce.delete(request).await {
            cleanup.push(format!("{request}: {error:#}"));
        }
    }
    if let Some(id) = &snapshot_id
        && let Err(error) = gce.delete_snapshot(id).await
    {
        cleanup.push(format!("snapshot {id}: {error:#}"));
    }
    match gce.list().await {
        Ok(left) if !left.is_empty() => cleanup.push(format!("instances left: {}", left.len())),
        Err(error) => cleanup.push(format!("list: {error:#}")),
        _ => {}
    }
    match gce.list_snapshots().await {
        Ok(left) if !left.is_empty() => cleanup.push(format!("snapshots left: {}", left.len())),
        Err(error) => cleanup.push(format!("list_snapshots: {error:#}")),
        _ => {}
    }
    println!("\n{:<4} {:>8}  step", "", "seconds");
    for (label, secs, ok) in steps.lock().unwrap().iter() {
        println!(
            "{:<4} {secs:>8.1}  {label}",
            if *ok { "PASS" } else { "FAIL" }
        );
    }
    if let Err(error) = &result {
        println!("FAILED: {error:#}");
    }
    result?;
    ensure!(cleanup.is_empty(), "cleanup failed: {}", cleanup.join("; "));
    println!("ok");
    Ok(())
}
