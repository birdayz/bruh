//! `dial-stdio`: the remote end of an `ssh://` endpoint. Bytes from stdin go
//! to the host socket and back to stdout; stdin's end becomes a half-close of
//! the socket, and the socket's end ends the relay.

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub async fn relay<S, R, W>(stream: S, stdin: &mut R, stdout: &mut W) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
{
    let (mut from_host, mut to_host) = tokio::io::split(stream);
    let up = async {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let n = stdin.read(&mut buffer).await.unwrap_or_default();
            if n == 0 {
                let _ = to_host.shutdown().await;
                return;
            }
            if to_host.write_all(&buffer[..n]).await.is_err() {
                return;
            }
        }
    };
    let down = async {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let n = from_host
                .read(&mut buffer)
                .await
                .context("read the host socket")?;
            if n == 0 {
                return Ok::<_, anyhow::Error>(());
            }
            stdout
                .write_all(&buffer[..n])
                .await
                .context("write stdout")?;
            stdout.flush().await.context("write stdout")?;
        }
    };
    tokio::pin!(up, down);
    let mut uploading = true;
    loop {
        tokio::select! {
            () = &mut up, if uploading => uploading = false,
            // The host closed: nothing more can arrive, whatever stdin does.
            result = &mut down => return result,
        }
    }
}
