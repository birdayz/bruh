//! Loopback-only TCP forwarding through the provider's authenticated Docker
//! transport. No container/host port publishing or restart is required.
use crate::{
    broker::Broker,
    docker::Docker,
    mount::{Lease, shared_lease},
};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::{Child, Command},
    sync::{Mutex as AsyncMutex, Semaphore, oneshot},
    task::{JoinHandle, JoinSet},
};

const CONNECTIONS: usize = 32;
#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    pub computer: String,
    pub request_id: String,
    pub docker_context: String,
    pub local_address: String,
    pub local_port: u16,
    pub remote_port: u16,
    pub state: String,
    pub last_error: Option<String>,
}
struct Forward {
    entry: Entry,
    spec: crate::DockerConfig,
    error: Arc<Mutex<Option<String>>>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    _lease: Lease,
}
impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
    }
}
#[derive(Default)]
pub struct Manager {
    forwards: AsyncMutex<BTreeMap<(String, u16), Forward>>,
}
impl Manager {
    pub async fn entries(&self) -> Vec<Entry> {
        self.forwards
            .lock()
            .await
            .values()
            .map(|f| {
                let mut entry = f.entry.clone();
                entry.last_error = f.error.lock().unwrap().clone();
                if f.task.is_finished() {
                    entry.state = "stopped".into();
                }
                entry
            })
            .collect()
    }
    pub async fn forward(
        &self,
        computer: &str,
        docker: &Docker,
        request: &str,
        config: &Path,
        remote_port: u16,
        local_port: u16,
    ) -> Result<Entry> {
        if remote_port == 0 {
            bail!("remote_port must be between 1 and 65535");
        }
        let mut forwards = self.forwards.lock().await;
        for ((id, port), forward) in forwards.iter() {
            if id == computer
                && (forward.entry.request_id != request || forward.spec != docker.config)
            {
                bail!(
                    "existing forwards belong to a different sandbox generation; unforward before accessing its replacement"
                );
            }
            if id == computer
                && forward.entry.remote_port == remote_port
                && (local_port == 0 || *port == local_port)
            {
                if forward.task.is_finished() {
                    bail!("forward has stopped; unforward_port before retrying");
                }
                return Ok(forward.entry.clone());
            }
        }
        let lease = shared_lease(config, request)?;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, local_port))
            .await
            .context("bind controller loopback port")?;
        let broker =
            Arc::new(Broker::start(docker, request, "tcp", &remote_port.to_string()).await?);
        let address = listener.local_addr()?;
        let entry = Entry {
            computer: computer.into(),
            request_id: request.into(),
            docker_context: docker.config.context.clone(),
            local_address: address.to_string(),
            local_port: address.port(),
            remote_port,
            state: "listening".into(),
            last_error: None,
        };
        let error = Arc::new(Mutex::new(None));
        let reported = error.clone();
        let (stop, mut stopping) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            let slots = Arc::new(Semaphore::new(CONNECTIONS));
            let mut heartbeat = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = &mut stopping => break,
                    _ = heartbeat.tick() => { if broker.is_finished() { *reported.lock().unwrap() = Some("sandbox broker lease ended; unforward and recreate the forward".into()); break; } },
                    Some(_) = connections.join_next(), if !connections.is_empty() => {},
                    accepted = listener.accept() => {
                        let (socket, _) = match accepted {
                            Ok(value) => value,
                            Err(error) => { *reported.lock().unwrap() = Some(error.to_string()); break; },
                        };
                        let Ok(permit) = slots.clone().try_acquire_owned() else {
                            *reported.lock().unwrap() = Some("connection limit reached (32); new connection rejected".into());
                            drop(socket); continue;
                        };
                        let command = broker.command();
                        let reported = reported.clone();
                        connections.spawn(async move {
                            let _permit = permit;
                            if let Err(error) = bridge(socket, command).await { *reported.lock().unwrap() = Some(format!("{error:#}")); }
                        });
                    }
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
            if let Ok(broker) = Arc::try_unwrap(broker) {
                broker.close().await;
            }
        });
        // Spawn/record is synchronous; cancellation never leaves an unowned listener.
        forwards.insert(
            (computer.into(), address.port()),
            Forward {
                entry: entry.clone(),
                spec: docker.config.clone(),
                error,
                stop: Some(stop),
                task,
                _lease: lease,
            },
        );
        Ok(entry)
    }
    pub async fn unforward(&self, computer: &str, local_port: u16) -> Result<()> {
        let mut forwards = self.forwards.lock().await;
        let key = (computer.into(), local_port);
        let f = forwards
            .get_mut(&key)
            .context("no port forward owned by this session for that computer/local_port")?;
        if let Some(stop) = f.stop.take() {
            let _ = stop.send(());
        }
        // Keep lease/record if this wait is cancelled; retry can finish cleanup.
        let _ = (&mut f.task).await;
        forwards.remove(&key);
        Ok(())
    }
    pub async fn close(&self) {
        let keys: Vec<_> = self.forwards.lock().await.keys().cloned().collect();
        for (computer, port) in keys {
            let _ = self.unforward(&computer, port).await;
        }
    }
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(pid) = self.0.id() {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        let _ = self.0.start_kill();
    }
}
async fn bridge(
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    mut command: Command,
) -> Result<()> {
    let mut process = Process(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0)
            .spawn()
            .context("start sandbox TCP transport")?,
    );
    let mut input = process.0.stdin.take().unwrap();
    let mut output = process.0.stdout.take().unwrap();
    let mut stderr = process.0.stderr.take().unwrap();
    let (mut read, mut write) = tokio::io::split(socket);
    let errors = async move {
        let mut kept = Vec::new();
        let mut buf = [0; 4096];
        loop {
            let n = stderr.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            let keep = n.min(8192usize.saturating_sub(kept.len()));
            kept.extend_from_slice(&buf[..keep]);
        }
        Ok::<_, std::io::Error>(kept)
    };
    // Downloads reaching EOF close the connection even if the client still keeps
    // its write half open. Upload EOF preserves half-close until response EOF.
    let data = async {
        let upload = async move {
            tokio::io::copy(&mut read, &mut input).await?;
            input.shutdown().await?;
            // A pipe shutdown alone does not close ChildStdin on every platform.
            // Drop the descriptor so Docker forwards EOF to the sandbox adapter.
            drop(input);
            Ok::<_, std::io::Error>(())
        };
        let download = async {
            tokio::io::copy(&mut output, &mut write).await?;
            write.shutdown().await
        };
        tokio::pin!(download);
        tokio::select! {
            result = upload => { result?; download.await },
            result = &mut download => result,
        }
    };
    // A bounded idle lifetime is enforced by the sandbox socket; a hard upper
    // bound also prevents an abandoned Docker/SSH invocation living forever.
    let ((), errors) = tokio::time::timeout(Duration::from_secs(24 * 60 * 60), async {
        tokio::try_join!(data, errors)
    })
    .await
    .context("TCP forward reached its 24-hour connection limit")??;
    let status = tokio::time::timeout(Duration::from_secs(5), process.0.wait())
        .await
        .context("TCP transport did not exit")??;
    if !status.success() {
        bail!(
            "TCP transport {status}: {}",
            String::from_utf8_lossy(&errors).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn half_close_delivers_eof_to_child_then_preserves_reply() {
        let (mut client, server) = tokio::io::duplex(1024);
        let mut command = Command::new("python3");
        command.args([
            "-c",
            "import sys; data=sys.stdin.buffer.read(); sys.stdout.buffer.write(b'reply:'+data)",
        ]);
        let task = tokio::spawn(bridge(server, command));
        client.write_all(b"request").await.unwrap();
        client.shutdown().await.unwrap();
        let mut reply = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply, b"reply:request");
        task.await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn remote_eof_does_not_wait_for_client_to_close_its_write_half() {
        let (mut client, server) = tokio::io::duplex(1024);
        let mut command = Command::new("python3");
        command.args(["-c", "import sys; sys.stdout.write('done')"]);
        let task = tokio::spawn(bridge(server, command));
        let mut reply = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply, b"done");
        task.await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn dropping_owned_process_terminates_it() {
        let child = Command::new("python3")
            .args(["-c", "import time; time.sleep(60)"])
            .kill_on_drop(true)
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        drop(Process(child));
        tokio::time::timeout(Duration::from_secs(3), async {
            while unsafe { libc::kill(pid as i32, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}
