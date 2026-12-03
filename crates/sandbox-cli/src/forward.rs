//! `port-forward`: local listeners, one `GuestService.Connect` per accepted
//! connection, until shut down.

use crate::Io;
use crate::args::Forward;
use anyhow::{Context, Result};
use bruh_sandbox_api::client::Transport;
use bruh_sandbox_api::service::GuestServiceClient;
use std::future::Future;
use std::pin::Pin;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

pub async fn bind(ports: &[Forward]) -> Result<Vec<(TcpListener, u16)>> {
    let mut listeners = vec![];
    for port in ports {
        let listener = TcpListener::bind((port.address.as_str(), port.local))
            .await
            .with_context(|| format!("listen on {}:{}", port.address, port.local))?;
        listeners.push((listener, port.remote));
    }
    Ok(listeners)
}

/// Print where each listener is, then serve them until `shutdown`.
pub async fn serve(
    client: GuestServiceClient<Transport>,
    listeners: Vec<(TcpListener, u16)>,
    io: &mut Io,
    shutdown: Pin<Box<dyn Future<Output = ()> + Send>>,
) -> Result<()> {
    let (log_tx, mut log_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut tasks = tokio::task::JoinSet::new();
    for (listener, remote) in listeners {
        let local = listener.local_addr()?;
        io.stdout
            .write_all(format!("forwarding {local} -> {remote}\n").as_bytes())
            .await?;
        io.stdout.flush().await?;
        let client = client.clone();
        let log = log_tx.clone();
        tasks.spawn(async move {
            loop {
                let (stream, peer) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        let _ = log.send(format!("accept on {local}: {error}"));
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let client = client.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    if let Err(error) =
                        bruh_sandbox_api::forward::forward(&client, stream, "", remote).await
                    {
                        let _ = log.send(format!(
                            "{peer} -> {local} -> {remote}: {}",
                            crate::describe(&error)
                        ));
                    }
                });
            }
        });
    }
    drop(log_tx);
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => break,
            Some(line) = log_rx.recv() => {
                let _ = io
                    .stderr
                    .write_all(format!("bruh-sandbox: port-forward {line}\n").as_bytes())
                    .await;
                let _ = io.stderr.flush().await;
            }
        }
    }
    tasks.abort_all();
    Ok(())
}
