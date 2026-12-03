//! The two Unix sockets Firecracker serves in a jail: its HTTP API (pause,
//! resume, state, Ctrl-Alt-Del) and its vsock device's host side, where
//! `CONNECT <port>\n` answered by `OK <host port>\n` turns the connection into
//! a byte stream to that guest port.
//!
//! Jail paths are longer than `sun_path` allows, so a socket is dialled
//! through its directory's descriptor (`/proc/self/fd/N/name`).
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// A response head larger than this is not Firecracker's.
const HEAD_LIMIT: usize = 64 * 1024;
const BODY_LIMIT: usize = 1024 * 1024;

/// Connects to a Unix socket at any path length without following symlinks on
/// the socket or its parent directory.
pub(crate) async fn connect_unix(path: &Path) -> Result<UnixStream> {
    let parent = path.parent().context("socket has no directory")?;
    let name = path.file_name().context("socket has no name")?;
    let name_c = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(name))
        .context("socket name contains NUL")?;
    let directory = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(parent)
        .with_context(|| format!("open {}", parent.display()))?;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name_c.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("open {}", path.display()));
    }
    let socket = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    let metadata = socket.metadata()?;
    ensure!(
        std::os::unix::fs::FileTypeExt::is_socket(&metadata.file_type()),
        "{} is not a Unix socket",
        path.display()
    );
    let short = Path::new("/proc/self/fd").join(socket.as_raw_fd().to_string());
    let stream = UnixStream::connect(&short)
        .await
        .with_context(|| format!("connect to {}", path.display()));
    drop(socket);
    drop(directory);
    stream
}

use std::os::unix::fs::OpenOptionsExt;

/// One request; the status and the body.
pub(crate) async fn request(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(u16, Vec<u8>)> {
    let mut stream = connect_unix(socket).await?;
    let body = body
        .map(serde_json::to_vec)
        .transpose()?
        .unwrap_or_default();
    let mut message = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    message.extend(body);
    stream.write_all(&message).await?;
    read_response(&mut stream).await
}

async fn read_response(stream: &mut UnixStream) -> Result<(u16, Vec<u8>)> {
    let mut buffer = Vec::new();
    let end = loop {
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        ensure!(buffer.len() < HEAD_LIMIT, "oversized Firecracker response");
        let mut chunk = [0; 4096];
        let read = stream.read(&mut chunk).await?;
        ensure!(read > 0, "Firecracker closed the API connection");
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = std::str::from_utf8(&buffer[..end]).context("non-UTF-8 Firecracker response")?;
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .context("malformed Firecracker status line")?;
    let length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.trim().parse::<usize>())
        .transpose()
        .context("malformed Content-Length")?
        .unwrap_or(0);
    ensure!(length <= BODY_LIMIT, "oversized Firecracker response body");
    let mut body = buffer[end..].to_vec();
    while body.len() < length {
        let mut chunk = vec![0; (length - body.len()).min(64 * 1024)];
        let read = stream.read(&mut chunk).await?;
        ensure!(read > 0, "Firecracker closed the API connection mid-body");
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(length);
    Ok((status, body))
}

/// A 2xx, or an error carrying Firecracker's `fault_message`.
pub(crate) async fn call(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&Value>,
    deadline: Duration,
) -> Result<Value> {
    let (status, body) = tokio::time::timeout(deadline, request(socket, method, path, body))
        .await
        .with_context(|| format!("Firecracker {method} {path} timed out"))??;
    let value: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or_else(|_| String::from_utf8_lossy(&body).into())
    };
    if !(200..300).contains(&status) {
        let fault = value["fault_message"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string());
        bail!("Firecracker {method} {path} failed ({status}): {fault}");
    }
    Ok(value)
}

/// Reads one line (at most 4 KiB) and requires it to be `expected`; a guest
/// error line (`error …`) becomes the error.
pub(crate) async fn expect_line(stream: &mut UnixStream, expected: &[u8]) -> Result<()> {
    let mut line = Vec::new();
    loop {
        let mut byte = [0];
        let read = stream.read(&mut byte).await?;
        ensure!(read == 1, "the guest closed the control connection");
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
        ensure!(line.len() < 4096, "oversized control answer");
    }
    if line != expected {
        bail!(
            "the guest answered {:?}",
            String::from_utf8_lossy(&line).trim()
        );
    }
    Ok(())
}

/// A byte stream to a guest vsock port.
pub(crate) async fn connect_vsock(socket: &Path, port: u32) -> Result<UnixStream> {
    let mut stream = connect_unix(socket).await?;
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .await?;
    // Byte by byte: whatever follows the line is the guest's.
    let mut line = Vec::new();
    loop {
        let mut byte = [0];
        let read = stream.read(&mut byte).await?;
        ensure!(read == 1, "the guest does not listen on vsock port {port}");
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        ensure!(line.len() < 64, "malformed vsock handshake");
    }
    ensure!(
        line.starts_with(b"OK "),
        "vsock port {port} refused: {}",
        String::from_utf8_lossy(&line)
    );
    Ok(stream)
}
