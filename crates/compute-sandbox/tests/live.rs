//! Opt-in end-to-end check against a running root `bruh-sandbox-hostd`. It needs
//! the real service, gVisor, a Btrfs pool and registry access, so it is ignored:
//! BRUH_SANDBOX_LIVE_HOST=/run/bruh-sandbox/hostd.sock cargo test -p bruh-compute-sandbox --test live -- --ignored
use anyhow::{Context, Result, ensure};
use bruh_compute::{MutationContext, Provider};
use bruh_compute_sandbox::{Config, SandboxHost};
use bruh_core::computer::{Computer, ExecRequest};
use std::{path::Path, time::Duration};

fn config(snapshot: Option<String>) -> Result<Config> {
    let endpoint = std::env::var("BRUH_SANDBOX_LIVE_HOST").context("set BRUH_SANDBOX_LIVE_HOST")?;
    Ok(Config {
        endpoint,
        image: std::env::var("BRUH_SANDBOX_LIVE_IMAGE")
            .unwrap_or_else(|_| "docker.io/library/debian:bookworm-slim".into()),
        platform: "linux/amd64".into(),
        runtime: bruh_compute_sandbox::Runtime::Gvisor,
        cpu_millis: Some(1000),
        memory_bytes: Some(512 * 1024 * 1024),
        disk_bytes: None,
        cpu_request_millis: None,
        memory_request_bytes: None,
        effective_resources: None,
        pids_limit: 256,
        snapshot,
        host_id: None,
        network: std::env::var("BRUH_SANDBOX_LIVE_NETWORK")
            .ok()
            .map(|n| serde_json::from_value(serde_json::Value::String(n)))
            .transpose()?
            .unwrap_or_default(),
        // BRUH_SANDBOX_LIVE_HOST may be ssh://[user@]host; this runs there.
        remote_command: std::env::var("BRUH_SANDBOX_LIVE_REMOTE_COMMAND").ok(),
        // BRUH_SANDBOX_LIVE_DOCKER=1 (with network full): a Docker engine inside.
        docker: std::env::var_os("BRUH_SANDBOX_LIVE_DOCKER").is_some(),
        docker_storage_bytes: None,
        reserved: false,
    })
}
async fn create(snapshot: Option<String>) -> Result<(String, SandboxHost)> {
    let id = uuid::Uuid::new_v4().to_string();
    let frozen = SandboxHost::new("live".into(), config(snapshot)?)?
        .prepare(&id, &format!("live-{id}"))
        .await
        .context("prepare")?;
    let provider = SandboxHost::new("live".into(), frozen)?;
    let instance = provider.create(&id).await.context("create")?;
    ensure!(
        instance.state == "running",
        "created sandbox is {}",
        instance.state
    );
    Ok((id, provider))
}
async fn sh(computer: &dyn Computer, command: &str) -> Result<String> {
    let out = computer
        .exec(ExecRequest {
            command: command.into(),
            cwd: "/workspace".into(),
            timeout: Duration::from_secs(60),
        })
        .await
        .with_context(|| format!("exec `{command}`"))?;
    let text = String::from_utf8_lossy(&out.output).into_owned();
    ensure!(
        out.exit_code == 0,
        "`{command}` exited {}: {text}",
        out.exit_code
    );
    Ok(text)
}
async fn lifecycle(provider: &SandboxHost, id: &str, action: &str) -> Result<()> {
    let state = provider
        .inspect_lifecycle(id)
        .await?
        .context("missing lifecycle")?;
    let context = MutationContext {
        operation_id: uuid::Uuid::new_v4().to_string(),
        expected_revision: state["revision"].as_u64(),
    };
    let mut operation = match action {
        "pause" => provider.pause(id, &context).await?,
        "start" => provider.start(id, &context).await?,
        _ => provider.suspend_filesystem(id, &context).await?,
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while operation.state == "accepted" {
        ensure!(
            tokio::time::Instant::now() < deadline,
            "{action} still accepted: {operation:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        operation = provider
            .operation(&context.operation_id)
            .await?
            .context("accepted operation lookup")?;
    }
    ensure!(operation.state == "converged", "{action} -> {operation:?}");
    // The host retains historical operations by ID, not just the last one.
    let lookup = provider
        .operation(&context.operation_id)
        .await?
        .context("operation lookup")?;
    ensure!(lookup.state == "converged", "lookup {lookup:?}");
    // Replaying the identical intent returns the recorded result, not a second mutation.
    let replay = match action {
        "pause" => provider.pause(id, &context).await?,
        "start" => provider.start(id, &context).await?,
        _ => provider.suspend_filesystem(id, &context).await?,
    };
    ensure!(replay.state == "converged", "replay {replay:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a running root bruh-sandbox-hostd, gVisor, Btrfs and registry access"]
async fn lifecycle_checkpoint_and_clone_against_real_host() -> Result<()> {
    let (id, provider) = create(None).await?;
    let computer = provider.connect(&id).await.context("connect")?;
    let who = sh(&*computer, "id -u; head -n 1 /etc/os-release; uname -r").await?;
    ensure!(
        who.starts_with("1000\n"),
        "workload must not run as root: {who}"
    );
    // `none`: loopback only, no route out. `full` (BRUH_SANDBOX_LIVE_NETWORK=full):
    // outbound IPv4 and DNS work.
    let net = sh(
        &*computer,
        "cat /proc/net/dev; (exec 3<>/dev/tcp/1.1.1.1/80) 2>&1 && echo CONNECTED || echo NO-NETWORK",
    )
    .await?;
    println!("{net}");
    if provider.config.network.is_none() {
        ensure!(
            net.contains("NO-NETWORK") && !net.contains("CONNECTED"),
            "sandbox reached the network: {net}"
        );
    } else {
        ensure!(
            net.contains("CONNECTED"),
            "sandbox has no outbound network: {net}"
        );
        let dns = sh(&*computer, "getent hosts deb.debian.org || echo NO-DNS").await?;
        ensure!(
            !dns.contains("NO-DNS"),
            "sandbox cannot resolve names: {dns}"
        );
    }
    if provider.config.docker {
        // The engine answers as the workload user, and nested containers run.
        let info = sh(&*computer, "docker info --format '{{.ServerVersion}}'").await?;
        ensure!(!info.trim().is_empty(), "no Docker engine: {info}");
        let run = sh(&*computer, "docker run --rm busybox echo nested-ok").await?;
        ensure!(run.contains("nested-ok"), "nested container failed: {run}");
    }
    computer
        .write(Path::new("/workspace/note.txt"), b"before suspend\n")
        .await
        .context("write note")?;
    ensure!(
        computer
            .read(Path::new("/workspace/note.txt"))
            .await
            .context("read note")?
            == b"before suspend\n"
    );

    lifecycle(&provider, &id, "pause").await?;
    ensure!(
        sh(&*computer, "true").await.is_err(),
        "a paused sandbox admitted new work"
    );
    lifecycle(&provider, &id, "start").await?;
    sh(&*computer, "test -f /workspace/note.txt").await?;
    // Processes are frozen and thawed by pause/start, so background work survives.
    sh(
        &*computer,
        "sleep 300 >/dev/null 2>&1 & echo $! > /workspace/bg.pid",
    )
    .await?;

    // A live snapshot: running, connected, with a background process. It holds
    // every completed write, and the sandbox keeps running through it.
    computer
        .write(Path::new("/workspace/live.txt"), b"captured live\n")
        .await?;
    let live = provider
        .snapshot(&id, &format!("live-{id}"))
        .await
        .context("live snapshot")?;
    ensure!(
        provider.inspect(&id).await?.context("source")?.state == "running",
        "a live snapshot stopped its source"
    );
    sh(&*computer, "kill -0 $(cat /workspace/bg.pid)")
        .await
        .context("process survives a live snapshot")?;
    computer
        .write(Path::new("/workspace/after.txt"), b"after\n")
        .await?;
    let (live_clone_id, live_clone) = create(Some(live.id.clone())).await?;
    let live_copy = live_clone.connect(&live_clone_id).await?;
    ensure!(sh(&*live_copy, "cat /workspace/live.txt").await? == "captured live\n");
    ensure!(
        sh(&*live_copy, "test ! -e /workspace/after.txt")
            .await
            .is_ok(),
        "a live snapshot contains a later write"
    );
    live_clone.delete(&live_clone_id).await?;
    provider.delete_snapshot(&live.id).await?;

    lifecycle(&provider, &id, "suspend_filesystem").await?;
    let state = provider.inspect_lifecycle(&id).await?.unwrap();
    ensure!(
        state["execution"] == "suspended" && state["suspension_kind"] == "filesystem",
        "{state}"
    );
    let snapshot = provider.snapshot(&id, "live-base").await?;
    ensure!(
        provider.snapshot(&id, "live-base").await? == snapshot,
        "repeat capture must return the original"
    );

    lifecycle(&provider, &id, "start").await?;
    let computer = provider.connect(&id).await?;
    ensure!(sh(&*computer, "cat /workspace/note.txt").await? == "before suspend\n");
    // Filesystem suspension is a cold restart: the old process does not survive.
    ensure!(
        sh(&*computer, "kill -0 $(cat /workspace/bg.pid)")
            .await
            .is_err(),
        "process survived filesystem suspension"
    );

    let (clone_id, clone) = create(Some(snapshot.id.clone())).await?;
    let copy = clone.connect(&clone_id).await?;
    ensure!(sh(&*copy, "cat /workspace/note.txt").await? == "before suspend\n");
    copy.write(Path::new("/workspace/clone-only.txt"), b"clone\n")
        .await?;
    ensure!(
        sh(&*computer, "test ! -e /workspace/clone-only.txt")
            .await
            .is_ok(),
        "clone write leaked into its source"
    );
    ensure!(
        clone.delete_snapshot(&snapshot.id).await.is_err(),
        "deleted a snapshot pinned by a clone"
    );

    clone.delete(&clone_id).await?;
    provider.delete(&id).await?;
    provider.delete(&id).await?; // Idempotent retry.
    provider.delete_snapshot(&snapshot.id).await?;
    ensure!(
        SandboxHost::new("live".into(), config(None)?)?
            .prepare(&id, &format!("live-{id}"))
            .await
            .is_err(),
        "a deleted identity was reused"
    );
    Ok(())
}

/// Prints phase latencies (median of runs) against a real host. `prepare` includes
/// a registry round trip to resolve the tag; the base image is already cached.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a running root bruh-sandbox-hostd, gVisor, Btrfs and registry access"]
async fn startup_timings() -> Result<()> {
    use std::{collections::BTreeMap, time::Instant};
    let mut times: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    let mut record = |phase, start: Instant| {
        times
            .entry(phase)
            .or_default()
            .push(start.elapsed().as_secs_f64() * 1e3)
    };
    let runs = std::env::var("BRUH_SANDBOX_TIMING_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    for _ in 0..runs {
        let id = uuid::Uuid::new_v4().to_string();
        let t = Instant::now();
        let frozen = SandboxHost::new("timing".into(), config(None)?)?
            .prepare(&id, &format!("live-{id}"))
            .await?;
        record("1 prepare (tag->digest, reserve)", t);
        let provider = SandboxHost::new("timing".into(), frozen)?;
        let t = Instant::now();
        provider.create(&id).await?;
        record("2 create (fresh sandbox running)", t);
        let t = Instant::now();
        let computer = provider.connect(&id).await?;
        sh(&*computer, "true").await?;
        record("3 connect + first exec", t);
        let t = Instant::now();
        sh(&*computer, "true").await?;
        record("4 warm exec", t);
        let t = Instant::now();
        lifecycle(&provider, &id, "pause").await?;
        record("5 pause", t);
        let t = Instant::now();
        lifecycle(&provider, &id, "start").await?;
        sh(&*computer, "true").await?;
        record("6 start from paused + exec", t);
        let t = Instant::now();
        lifecycle(&provider, &id, "suspend_filesystem").await?;
        record("7 suspend_filesystem", t);
        let t = Instant::now();
        lifecycle(&provider, &id, "start").await?;
        sh(&*provider.connect(&id).await?, "true").await?;
        record("8 start from suspended + exec", t);
        lifecycle(&provider, &id, "suspend_filesystem").await?;
        let snapshot = provider.snapshot(&id, &format!("timing-{id}")).await?;
        let t = Instant::now();
        let (clone_id, clone) = create(Some(snapshot.id.clone())).await?;
        sh(&*clone.connect(&clone_id).await?, "true").await?;
        record("9 clone (prepare+create) + exec", t);
        let t = Instant::now();
        clone.delete(&clone_id).await?;
        record("a delete", t);
        provider.delete(&id).await?;
        provider.delete_snapshot(&snapshot.id).await?;
    }
    for (phase, mut ms) in times {
        ms.sort_by(f64::total_cmp);
        println!(
            "{phase:<36} median {:>7.0} ms   min {:>7.0}   max {:>7.0}",
            ms[ms.len() / 2],
            ms[0],
            ms[ms.len() - 1]
        );
    }
    Ok(())
}
