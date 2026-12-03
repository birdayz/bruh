//! Port forwarding: one local byte stream carried over one
//! `GuestService.Connect` to a TCP address inside a sandbox
//! ([RFC 0026](../../../docs/rfcs/0026-sandbox-api.md), "Port forwarding").

use crate::client::Transport;
use crate::pb;
use crate::service::GuestServiceClient;
use anyhow::{Context, Result, bail};
use pb::__buffa::oneof::connect_request::Part as Up;
use pb::__buffa::oneof::connect_response::Part as Down;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Bytes read from the local stream are sent in pieces of at most this size.
const CHUNK: usize = 64 * 1024;

/// Connect to `host:port` inside the sandbox and carry `stream`'s bytes both
/// ways. An empty host asks the guest to try 127.0.0.1, then ::1 on failure;
/// explicit hosts are passed through without that default loopback fallback.
/// The local end of file is
/// passed on as a half-close (the remote connection's write side is shut
/// down, and its replies still arrive). The remote end ends the forward: the
/// guest has closed that connection, so nothing more sent from here could
/// arrive; `stream`'s write side is shut down and `stream` dropped, even if
/// the local client keeps its own write side open. A refused address fails
/// with the guest's `unavailable` before any byte is read from `stream`.
pub async fn forward<S>(
    guest: &GuestServiceClient<Transport>,
    stream: S,
    host: &str,
    port: u16,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let mut call = guest.connect().await?;
    call.send(pb::ConnectRequest {
        part: Some(Up::Start(Box::new(pb::ConnectStart {
            host: host.to_string(),
            port: port.into(),
            ..Default::default()
        }))),
        ..Default::default()
    })
    .await?;
    let (mut tx, mut rx) = call.into_split();
    match rx.message().await? {
        Some(message) => match message.to_owned_message().part {
            Some(Down::Connected(_)) => {}
            _ => bail!("the guest answered Connect without `connected`"),
        },
        None => bail!("the guest ended Connect before connecting"),
    }

    let (mut reader, mut writer) = tokio::io::split(stream);
    let up = async {
        let mut buffer = vec![0u8; CHUNK];
        loop {
            // A local reset ends this direction like an end of file.
            let n = reader.read(&mut buffer).await.unwrap_or_default();
            if n == 0 {
                tx.close_send();
                return;
            }
            let message = pb::ConnectRequest {
                part: Some(Up::Data(buffer[..n].to_vec())),
                ..Default::default()
            };
            if tx.send(message).await.is_err() {
                // The call ended; the response side says why.
                return;
            }
        }
    };
    let down = async {
        while let Some(message) = rx.message().await? {
            if let Some(Down::Data(data)) = message.to_owned_message().part {
                writer
                    .write_all(&data)
                    .await
                    .context("write to the local connection")?;
            }
        }
        let _ = writer.shutdown().await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::pin!(up, down);
    let mut uploading = true;
    loop {
        tokio::select! {
            () = &mut up, if uploading => uploading = false,
            // Whatever `up` is still waiting for has nowhere to go.
            result = &mut down => return result,
        }
    }
}
