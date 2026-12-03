//! Opt-in live harness for bulk transfer to a GCE VM; creates and deletes one billable VM.
//! Never run by cargo test.
//!
//! `cargo run -p bruh-compute-gce --example gce_transfer -- CONFIG.json PROVIDER PROXY...`
//! creates a VM of provider PROVIDER (CONFIG.json: its `gce` config), writes its
//! `ssh_config` with `ProxyCommand PROXY... --instance N --zone Z --project P`, mounts
//! `/workspace` read-write at `$MOUNT` when set, prints the access as JSON, then waits
//! until the file `$STOP` exists and deletes the VM, also after a failure.
use anyhow::{Context, Result};
use bruh_compute::Provider;
use bruh_compute_gce::{Config, Gce, access};
use std::time::{Duration, Instant};

async fn run(
    gce: &Gce,
    request: &str,
    proxy: &[String],
    stop: &std::path::Path,
    mounts: &access::Mounts,
) -> Result<()> {
    let start = Instant::now();
    gce.create(request).await?;
    println!("create {:.1}s", start.elapsed().as_secs_f64());
    let start = Instant::now();
    gce.connect(request).await?;
    println!("connect {:.1}s", start.elapsed().as_secs_f64());
    let start = Instant::now();
    let ssh = gce.ssh_config(request, "bruh-transfer", proxy).await?;
    println!("ssh_config {:.1}s", start.elapsed().as_secs_f64());
    if let Some(mountpoint) = std::env::var_os("MOUNT") {
        let start = Instant::now();
        mounts
            .mount("vm", gce, request, mountpoint.as_ref(), false, || {
                Ok(Box::new(()))
            })
            .await?;
        println!("mount {:.1}s", start.elapsed().as_secs_f64());
    }
    println!("READY {}", serde_json::to_string(&ssh)?);
    while !stop.exists() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: gce_transfer CONFIG.json PROVIDER PROXY...";
    let config: Config = serde_json::from_slice(&std::fs::read(args.next().context(usage)?)?)?;
    let gce = Gce::new(args.next().context(usage)?, config)?;
    let proxy: Vec<String> = args.collect();
    let stop = std::path::PathBuf::from(std::env::var_os("STOP").context("set STOP")?);
    let request = uuid::Uuid::new_v4().to_string();
    let mounts = access::Mounts::default();
    let result = run(&gce, &request, &proxy, &stop, &mounts).await;
    if let Err(error) = &result {
        println!("FAIL {error:#}");
    }
    if let Err(error) = mounts.unmount("vm").await {
        println!("unmount: {error:#}");
    }
    let start = Instant::now();
    let deleted = gce.delete(&request).await;
    println!("delete {:.1}s {deleted:?}", start.elapsed().as_secs_f64());
    result.and(deleted)
}
