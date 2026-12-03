//! Opt-in live verification, not a cargo test (uses Docker / potentially SSH).
use anyhow::{Context, Result, ensure};
use bruh_compute_docker::{DockerConfig, Filesystem, Provider, docker::Docker};
use bruh_core::computer::ExecRequest;
use std::{
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[tokio::main]
async fn main() -> Result<()> {
    let context = std::env::args()
        .nth(1)
        .context("usage: docker_smoke CONTEXT [volume|tmpfs]")?;
    let filesystem = match std::env::args().nth(2).as_deref() {
        None | Some("volume") => Filesystem::Volume,
        Some("tmpfs") => Filesystem::Tmpfs {
            size_bytes: 512 * 1024 * 1024,
        },
        Some(_) => anyhow::bail!("expected volume or tmpfs"),
    };
    let provider = Docker::new(
        "smoke".into(),
        DockerConfig {
            context,
            image: "bruh-sandbox:dev".into(),
            filesystem,
            cpu_millis: Some(4000),
            memory_bytes: Some(2 * 1024 * 1024 * 1024),
            pids_limit: 1024,
            snapshot: None,
            privileged: false,
            dind: false,
        },
    )?;
    let request = format!(
        "smoke-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let result: Result<()> = async {
        let instance = provider.create(&request).await?;
        ensure!(provider.create(&request).await?.id == instance.id, "creation retry allocated a duplicate");
        ensure!(provider.list().await?.iter().any(|i| i.id == instance.id), "missing from inventory");
        let computer = provider.connect(&request).await?;
        let bytes = vec![b'x'; 300_000];
        computer.write(Path::new("/workspace/roundtrip"), &bytes).await?;
        ensure!(computer.read(Path::new("/workspace/roundtrip")).await? == bytes, "file roundtrip");
        let mut jobs = tokio::task::JoinSet::new();
        let started = Instant::now();
        for i in 0..32 {
            let computer = computer.clone();
            jobs.spawn(async move {
                let out = computer.exec(ExecRequest { command: format!("printf '{i}'; exit 7"), cwd: "/workspace".into(), timeout: Duration::from_secs(10) }).await?;
                ensure!(out.output == i.to_string().as_bytes() && out.exit_code == 7, "multiplexed command result");
                Ok::<_, anyhow::Error>(())
            });
        }
        while let Some(result) = jobs.join_next().await { result??; }
        println!("32 multiplexed commands: {:?}", started.elapsed());
        let output = computer.exec(ExecRequest {
            command: "set -e; rustc --version; gcc --version | head -1; python3 - <<'PY'\nimport os,time,concurrent.futures,hashlib\nt=time.monotonic()\nblob=b'x'*1048576\nwith open('io-workload','wb') as f:\n for _ in range(256): f.write(blob)\n f.flush(); os.fsync(f.fileno())\nprint('256 MiB write+fsync seconds:',round(time.monotonic()-t,3))\nt=time.monotonic()\nwith concurrent.futures.ThreadPoolExecutor(4) as ex:\n list(ex.map(lambda _:hashlib.sha256(blob).digest(), range(1024)))\nprint('1 GiB parallel SHA256 seconds:',round(time.monotonic()-t,3))\nos.remove('io-workload')\nPY".into(),
            cwd: "/workspace".into(), timeout: Duration::from_secs(60),
        }).await?;
        ensure!(output.exit_code == 0, "workload failed: {}", String::from_utf8_lossy(&output.output));
        println!("{}", String::from_utf8_lossy(&output.output));
        drop(computer);
        Ok(())
    }.await;
    // Cleanup even when assertions/workloads fail. An error retains the request
    // identity in this diagnostic rather than silently leaking unknown storage.
    provider
        .delete(&request)
        .await
        .with_context(|| format!("cleanup request {request}"))?;
    ensure!(
        provider.inspect(&request).await?.is_none(),
        "container survived deletion"
    );
    provider.delete(&request).await?;
    result?;
    println!(
        "Provision, retry, inventory, transport, workload, and repeated deletion passed ({request})."
    );
    Ok(())
}
