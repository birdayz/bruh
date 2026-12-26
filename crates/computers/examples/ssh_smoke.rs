//! Explicit live smoke test; never part of `cargo test`.
//! cargo run -p bruh-computers --example ssh_smoke -- alex@laptop
use anyhow::{Result, ensure};
use bruh_computers::ssh::{Ssh, SshConfig};
use bruh_core::{
    computer::{Computer, ExecRequest},
    tool::{ToolCtx, ToolOut},
    tools,
};
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::Duration};

async fn settle(out: ToolOut) -> bruh_core::tool::Done {
    match out {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(f) => f.await,
    }
}
async fn exec(
    ssh: &Ssh,
    cwd: PathBuf,
    command: &str,
    timeout: Duration,
) -> Result<bruh_core::computer::ExecOutput> {
    ssh.exec(ExecRequest {
        command: command.into(),
        cwd,
        timeout,
    })
    .await
}
#[tokio::main]
async fn main() -> Result<()> {
    let destination = std::env::args()
        .nth(1)
        .expect("explicit user@host required");
    let ssh = Arc::new(Ssh::connect(&SshConfig::destination(&destination)?).await?);
    let out = exec(
        &ssh,
        ssh.cwd.clone(),
        "mktemp -d /tmp/bruh-ssh-smoke.XXXXXXXX",
        Duration::from_secs(5),
    )
    .await?;
    ensure!(out.exit_code == 0, "mktemp failed");
    let scratch = String::from_utf8(out.output)?.trim().to_string();
    ensure!(
        scratch.starts_with("/tmp/bruh-ssh-smoke.")
            && scratch
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/-_.".contains(&c)),
        "unexpected scratch path"
    );
    println!("Connected via russh; scratch directory: {scratch}");
    let result = smoke(ssh.clone(), scratch.clone().into()).await;
    let cleanup = exec(
        &ssh,
        ssh.cwd.clone(),
        &format!("rm -rf -- '{scratch}'"),
        Duration::from_secs(5),
    )
    .await?;
    ensure!(cleanup.exit_code == 0, "cleanup failed: {scratch}");
    println!("Removed scratch directory.");
    result
}
async fn smoke(ssh: Arc<Ssh>, scratch: PathBuf) -> Result<()> {
    let ctx = ToolCtx {
        cwd: scratch.clone(),
    };
    let name = "nested/quote' and $ space.txt";
    let written = settle(
        tools::Write::default()
            .run_on(
                json!({"path":name,"content":"hello world\n"}),
                &ctx,
                ssh.as_ref(),
            )
            .await,
    )
    .await;
    ensure!(!written.is_error, "{}", written.text);
    let edited = settle(
        tools::Edit::default()
            .run_on(
                json!({"path":name,"old":"world","new":"SSH"}),
                &ctx,
                ssh.as_ref(),
            )
            .await,
    )
    .await;
    ensure!(!edited.is_error, "{}", edited.text);
    let read = settle(
        tools::Read::default()
            .run_on(json!({"path":name}), &ctx, ssh.as_ref())
            .await,
    )
    .await;
    ensure!(
        !read.is_error && read.text.contains("hello SSH"),
        "{}",
        read.text
    );
    let refused = settle(tools::Edit::default().run_on(json!({"path":name,"edits":[{"old":"hello","new":"changed"},{"old":"missing","new":"bad"}]}), &ctx, ssh.as_ref()).await).await;
    ensure!(refused.is_error, "invalid batch accepted");
    ensure!(
        ssh.read(&scratch.join(name)).await? == b"hello SSH\n",
        "failed edit changed file"
    );
    ssh.write(&scratch.join(name), b"x").await?;
    ensure!(
        ssh.read(&scratch.join(name)).await? == b"x",
        "overwrite did not truncate"
    );
    let out = exec(
        &ssh,
        scratch.clone(),
        "printf 'stdout'; printf 'stderr' >&2; exit 7",
        Duration::from_secs(5),
    )
    .await?;
    ensure!(
        out.exit_code == 7
            && out.output.windows(6).any(|w| w == b"stdout")
            && out.output.windows(6).any(|w| w == b"stderr"),
        "exit/output mismatch"
    );
    let out = exec(
        &ssh,
        scratch.clone(),
        "python3 -c 'print(\"x\" * 200000)'",
        Duration::from_secs(5),
    )
    .await?;
    ensure!(
        out.exit_code == 0 && out.truncated && out.output.len() == 60000,
        "output not bounded"
    );
    let out = exec(
        &ssh,
        scratch.clone(),
        "sleep 3; touch timeout-leak",
        Duration::from_millis(200),
    )
    .await?;
    ensure!(out.exit_code == 124, "timeout not reported");
    let worker = {
        let ssh = ssh.clone();
        let cwd = scratch.clone();
        tokio::spawn(async move {
            exec(
                &ssh,
                cwd,
                "touch started; sleep 3; touch cancel-leak",
                Duration::from_secs(10),
            )
            .await
        })
    };
    for _ in 0..50 {
        if ssh.read(&scratch.join("started")).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    ensure!(
        ssh.read(&scratch.join("started")).await.is_ok(),
        "cancellation command did not start"
    );
    worker.abort();
    let _ = worker.await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    ensure!(
        ssh.read(&scratch.join("timeout-leak")).await.is_err(),
        "timeout leaked process"
    );
    ensure!(
        ssh.read(&scratch.join("cancel-leak")).await.is_err(),
        "cancellation leaked process"
    );
    println!(
        "PASS: SFTP create/read/edit/truncate, quoted paths, failed-batch preservation, stdout/stderr, exit codes, output cap, timeout and cancellation."
    );
    Ok(())
}
