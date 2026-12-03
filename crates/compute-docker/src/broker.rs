//! Private data channels supervised by one long GuestService call (the broker). No
//! wire protocol or sandbox image upgrade is needed beyond Python/OpenSSH.
use crate::{Provider, docker::Docker};
use anyhow::{Context, Result, bail};
use bruh_core::computer::{Computer, ExecRequest};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    process::Command,
    task::{AbortHandle, JoinSet},
};

pub(crate) struct Broker {
    target: (PathBuf, String, String),
    name: String,
    mode: String,
    control: Arc<dyn Computer>,
    service: JoinSet<Result<bruh_core::computer::ExecOutput>>,
    running: AbortHandle,
}
impl Broker {
    pub async fn start(docker: &Docker, request: &str, mode: &str, value: &str) -> Result<Self> {
        let target = docker.stdio_target(request).await?;
        let control = docker.connect(request).await?;
        let name = format!(
            "bruh-access-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        let mut service = JoinSet::new();
        let running = service.spawn({
            let control = control.clone();
            let command = format!(
                "exec python3 -u -c {} {} {} {}",
                quote(include_str!("broker.py")),
                quote(&name),
                quote(mode),
                quote(value)
            );
            async move {
                control
                    .exec(ExecRequest {
                        command,
                        cwd: "/workspace".into(),
                        timeout: Duration::from_secs(24 * 60 * 60),
                    })
                    .await
            }
        });
        let mut broker = Self {
            target,
            name,
            mode: mode.into(),
            control,
            service,
            running,
        };
        let probe = format!(
            "python3 -c {} {}",
            quote(
                "import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(chr(0)+sys.argv[1]); s.close()"
            ),
            quote(&broker.name)
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if broker.is_finished() {
                let result = broker
                    .service
                    .join_next()
                    .await
                    .context("broker stopped")??;
                match result {
                    Ok(result) => bail!(
                        "sandbox access broker exited {}: {}",
                        result.exit_code,
                        String::from_utf8_lossy(&result.output)
                    ),
                    Err(error) => return Err(error).context("sandbox access broker failed"),
                }
            }
            let reply = broker
                .control
                .exec(ExecRequest {
                    command: probe.clone(),
                    cwd: "/workspace".into(),
                    timeout: Duration::from_secs(3),
                })
                .await?;
            if reply.exit_code == 0 {
                return Ok(broker);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("sandbox access broker did not become ready");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    pub fn is_finished(&self) -> bool {
        self.running.is_finished()
    }
    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.target.0);
        command.args([
            "--context",
            &self.target.1,
            "exec",
            "-i",
            &self.target.2,
            "python3",
            "-u",
            "-c",
            include_str!("stdio_connect.py"),
            &self.name,
            &self.mode,
        ]);
        command
    }
    pub async fn close(mut self) {
        self.service.abort_all();
        while self.service.join_next().await.is_some() {}
        // Flush an operation after cancellation on the same control stream before
        // dropping the connection; EOF/lease expiry remains the failure fallback.
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            self.control.exec(ExecRequest {
                command: "true".into(),
                cwd: "/workspace".into(),
                timeout: Duration::from_secs(2),
            }),
        )
        .await;
    }
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
