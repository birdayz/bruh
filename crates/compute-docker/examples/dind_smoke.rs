//! Opt-in privileged live smoke. Creates/deletes only disposable owned resources.
use anyhow::{Context, Result, ensure};
use bruh_compute_docker::{Provider, docker::Docker};
use bruh_core::computer::{Computer, ExecRequest};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

async fn exec(computer: &Arc<dyn Computer>, command: &str) -> Result<Vec<u8>> {
    let result = computer
        .exec(ExecRequest {
            command: format!("set -eu\n{command}"),
            cwd: "/workspace".into(),
            timeout: Duration::from_secs(240),
        })
        .await?;
    ensure!(
        result.exit_code == 0,
        "nested command failed: {}",
        String::from_utf8_lossy(&result.output)
    );
    Ok(result.output)
}

#[tokio::main]
async fn main() -> Result<()> {
    let context = std::env::args()
        .nth(1)
        .context("usage: dind_smoke DOCKER_CONTEXT")?;
    let docker = Docker::new(
        "dind-smoke".into(),
        serde_json::from_value(serde_json::json!({
            "context":context,"image":"bruh-sandbox-dind:dev","privileged":true,"dind":true,
            "memory_bytes":2147483648u64,"pids_limit":1024,
        }))?,
    )?;
    let request = format!(
        "dind-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let result: Result<()> = async {
        let instance = docker.create(&request).await?;
        ensure!(docker.create(&request).await?.id == instance.id, "retry allocated duplicate");
        let computer = docker.connect(&request).await?;
        exec(&computer, "test \"$(id -u):$(id -g)\" = 1000:1000; test \"$DOCKER_HOST\" = unix:///var/run/docker.sock; test \"$TESTCONTAINERS_HOST_OVERRIDE\" = 127.0.0.1; docker info; test -z \"$(docker ps -aq)\"").await?;
        // Public image pull is deliberately live, never part of cargo test.
        let output = exec(&computer, "docker run -d --name bruh-pg -e POSTGRES_PASSWORD=disposable-smoke-only -p 127.0.0.1::5432 postgres:17-alpine; for i in $(seq 1 100); do if docker exec bruh-pg pg_isready -U postgres >/dev/null 2>&1; then break; fi; sleep .2; done; docker exec bruh-pg psql -U postgres -c 'select 42'; port=$(docker port bruh-pg 5432/tcp); export PG_PORT=${port##*:}; python3 -c 'import os,socket; socket.create_connection((\"127.0.0.1\",int(os.environ[\"PG_PORT\"])),5).close()'; printf persisted > /workspace/marker").await?;
        println!("{}", String::from_utf8_lossy(&output));
        drop(computer);
        let stopped = tokio::process::Command::new("docker").args(["--context", &context, "container", "stop", "--time", "20", &instance.id]).status().await?;
        ensure!(stopped.success(), "outer stop failed");
        docker.create(&request).await?;
        let computer = docker.connect(&request).await?;
        exec(&computer, "test \"$(cat marker)\" = persisted; docker inspect bruh-pg >/dev/null; docker start bruh-pg >/dev/null; docker rm -f bruh-pg >/dev/null").await?;
        drop(computer);
        let killed = tokio::process::Command::new("docker").args(["--context", &context, "exec", "--user", "0:0", &instance.id, "sh", "-c", "kill -KILL \"$(cat /run/bruh-dind/docker.pid)\""]).status().await?;
        ensure!(killed.success(), "could not exercise nested daemon failure");
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if docker.inspect(&request).await?.context("source disappeared")?.state == "exited" { return Ok::<_, anyhow::Error>(()); }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.context("sandbox stayed running after its Docker daemon died")??;
        Ok(())
    }.await;
    if result.is_err() {
        let _ = tokio::process::Command::new("docker")
            .args([
                "--context",
                &context,
                "container",
                "logs",
                "--tail",
                "70",
                &format!("bruh-{request}"),
            ])
            .status()
            .await;
    }
    docker
        .delete(&request)
        .await
        .context("disposable DinD cleanup failed")?;
    ensure!(
        docker.inspect(&request).await?.is_none(),
        "container survived deletion"
    );
    for suffix in ["workspace", "docker-data"] {
        let output = tokio::process::Command::new("docker")
            .args([
                "--context",
                &context,
                "volume",
                "inspect",
                &format!("bruh-{request}-{suffix}"),
            ])
            .output()
            .await?;
        ensure!(
            !output.status.success()
                && String::from_utf8_lossy(&output.stderr).contains("no such volume"),
            "owned {suffix} was not reclaimed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    result?;
    println!(
        "PASS: supervised private DinD, UID 1000, nested Postgres/query/loopback port, retry, stop/restart persistence, daemon failure stops sandbox, container and both volumes reclaimed."
    );
    Ok(())
}
