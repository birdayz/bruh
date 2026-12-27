//! A [`Computer`] over a sandbox's `GuestService` ([RFC 0026]), and the byte
//! stream that carries it out of a child process (`docker exec … connect`).
//!
//! The connection belongs to the `GuestServiceClient` handed in: one HTTP/2
//! connection, multiplexing every call, reconnected by the transport when it
//! dies. A call in flight when the connection dies fails; nothing is replayed.
//! Dropping a call's future cancels the call, which kills its process group.
//!
//! [RFC 0026]: ../../../docs/rfcs/0026-sandbox-api.md
use anyhow::{Context, Result, bail, ensure};
use bruh_core::computer::{Computer, ExecOutput, ExecRequest};
use bruh_sandbox_api::{client::Transport, pb, service::GuestServiceClient};
use connectrpc::ConnectError;
use std::{
    path::Path,
    pin::Pin,
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    process::{Child, ChildStdin, ChildStdout},
};

/// Combined stdout and stderr returned by [`Computer::exec`].
pub const OUTPUT_LIMIT: usize = 60_000;
/// Data per `WriteFile` request, below the guest's 4 MiB message limit.
const WRITE_CHUNK: usize = 1024 * 1024;
/// Bounds a guest that stops answering past a command's own deadline.
const DEADLINE_GRACE: Duration = Duration::from_secs(30);

pub struct GuestComputer {
    guest: GuestServiceClient<Transport>,
}

impl GuestComputer {
    /// `guest` may be a guest's own service or a host's proxy to one sandbox.
    pub fn new(guest: GuestServiceClient<Transport>) -> Self {
        Self { guest }
    }

    /// Opens the connection now and checks that a guest answers.
    pub async fn check(&self) -> Result<pb::GetGuestResponse> {
        Ok(self
            .guest
            .get_guest(pb::GetGuestRequest::default())
            .await
            .map_err(guest_error)?
            .into_owned())
    }
}

fn path(path: &Path) -> Result<String> {
    ensure!(
        path.is_absolute(),
        "computer paths must be absolute: {}",
        path.display()
    );
    Ok(path
        .to_str()
        .context("computer paths must be UTF-8")?
        .to_owned())
}

/// Keeps the Connect code: `unavailable` (held, connection lost) and
/// `not_found` read differently to a model.
pub fn guest_error(error: ConnectError) -> anyhow::Error {
    use connectrpc::ErrorCode::*;
    let message = error.message.clone().unwrap_or_default();
    // Transport loss surfaces as one of these; the guest may already have
    // acted on the call, and the call is never sent again.
    let uncertain = match error.code {
        Unavailable | Unknown | Internal | Canceled | DeadlineExceeded => {
            " (if the connection was lost, the outcome is uncertain; the call is not retried)"
        }
        _ => "",
    };
    anyhow::anyhow!(
        "sandbox guest: {}: {message}{uncertain}",
        error.code.as_str()
    )
}

// With Connect streaming, a server can send an initial failure in the
// first stream message rather than as an HTTP error.
fn guest_read_error(error: ConnectError) -> anyhow::Error {
    if error.code == connectrpc::ErrorCode::NotFound {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            guest_error(error).into_boxed_dyn_error(),
        )
        .into()
    } else {
        guest_error(error)
    }
}

#[async_trait::async_trait]
impl Computer for GuestComputer {
    async fn read(&self, file: &Path) -> Result<Vec<u8>> {
        let mut stream = self
            .guest
            .read_file(pb::ReadFileRequest {
                path: path(file)?,
                ..Default::default()
            })
            .await
            .map_err(guest_read_error)?;
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.message().await.map_err(|e| {
            if bytes.is_empty() {
                guest_read_error(e)
            } else {
                guest_error(e)
            }
        })? {
            bytes.extend_from_slice(chunk.view().data);
        }
        Ok(bytes)
    }

    async fn entry_exists(&self, file: &Path) -> Result<bool> {
        let name = path(file)?;
        // Negotiate before accessing the destination; an unrecognized probe
        // becomes an ordinary read on old guests, which might open a FIFO.
        if self.check().await?.read_entry_probe {
            let mut stream = self
                .guest
                .read_file(pb::ReadFileRequest {
                    path: name.clone(),
                    probe_entry: true,
                    ..Default::default()
                })
                .await
                .map_err(guest_error)?;
            return stream
                .message()
                .await
                .map_err(guest_error)?
                .and_then(|message| message.view().entry_exists)
                .context("sandbox guest omitted the entry probe result");
        }
        // Old guests need stat: ordinary ReadFile follows the final symlink.
        self.entry_exists_by_stat(name).await
    }

    async fn write(&self, file: &Path, bytes: &[u8]) -> Result<()> {
        use pb::__buffa::oneof::write_file_request::Part;
        let header = pb::WriteFileRequest {
            part: Some(Part::Header(Box::new(pb::WriteFileHeader {
                path: path(file)?,
                ..Default::default()
            }))),
            ..Default::default()
        };
        let data = bytes.chunks(WRITE_CHUNK).map(|chunk| pb::WriteFileRequest {
            part: Some(Part::Data(chunk.to_vec())),
            ..Default::default()
        });
        let requests: Vec<_> = std::iter::once(header).chain(data).collect();
        let written = self
            .guest
            .write_file(futures_util::stream::iter(requests))
            .await
            .map_err(guest_error)?
            .into_owned()
            .bytes_written;
        ensure!(
            written == bytes.len() as u64,
            "sandbox guest wrote {written} of {} bytes",
            bytes.len()
        );
        Ok(())
    }

    async fn create_dir_all(&self, directory: &Path) -> Result<()> {
        self.guest
            .make_directory(pb::MakeDirectoryRequest {
                path: path(directory)?,
                parents: true,
                ..Default::default()
            })
            .await
            .map_err(guest_error)?;
        Ok(())
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        let timeout_ms: u64 = request
            .timeout
            .as_millis()
            .try_into()
            .context("deadline too large")?;
        // GuestService reads 0 as "no limit"; a Computer deadline never means
        // that. Like the local computer, a zero deadline has already passed.
        ensure!(timeout_ms > 0, "command timed out");
        let process = pb::ProcessSpec {
            shell: request.command,
            working_directory: path(&request.cwd)?,
            timeout_ms,
            output_limit_bytes: OUTPUT_LIMIT as u64,
            ..Default::default()
        };
        self.run_process(process, request.timeout).await
    }
}

impl GuestComputer {
    /// `entry_exists` on a guest without the native probe. Public for the
    /// tests, whose guests all have it.
    #[doc(hidden)]
    pub async fn entry_exists_by_stat(&self, name: String) -> Result<bool> {
        // stat does not follow a final symlink by default. Pass the path as
        // an argument, without a shell or interpretation of the filename.
        let timeout = Duration::from_secs(30);
        let out = self
            .run_process(
                pb::ProcessSpec {
                    argv: vec!["stat".into(), name.clone()],
                    working_directory: "/".into(),
                    timeout_ms: 30_000,
                    output_limit_bytes: OUTPUT_LIMIT as u64,
                    ..Default::default()
                },
                timeout,
            )
            .await
            .context("upgrade the guest daemon or provide stat on its PATH for patch creation")?;
        match (out.shell_exited, out.exit_code) {
            (true, 0) => return Ok(true),
            (true, 1) => {}
            _ => bail!(
                "guest could not check the destination: {}",
                String::from_utf8_lossy(&out.output).trim()
            ),
        }
        // stat exit 1 can also mean EACCES; require a genuine read NotFound.
        let check = async {
            let mut stream = self
                .guest
                .read_file(pb::ReadFileRequest {
                    path: name,
                    length: 1,
                    ..Default::default()
                })
                .await?;
            stream.message().await?;
            Ok::<_, ConnectError>(())
        };
        match tokio::time::timeout(timeout, check)
            .await
            .context("legacy destination probe timed out")?
        {
            Ok(()) => Ok(true),
            Err(e) if e.code == connectrpc::ErrorCode::NotFound => Ok(false),
            Err(e) => Err(guest_error(e)),
        }
    }

    async fn run_process(&self, process: pb::ProcessSpec, timeout: Duration) -> Result<ExecOutput> {
        use pb::__buffa::oneof::process_event::Event;
        let run = async {
            let mut stream = self
                .guest
                .run(pb::RunRequest {
                    process: process.into(),
                    ..Default::default()
                })
                .await
                .map_err(guest_error)?;
            let mut output = Vec::new();
            let mut truncated = false;
            while let Some(message) = stream.message().await.map_err(guest_error)? {
                match message
                    .to_owned_message()
                    .event
                    .into_option()
                    .and_then(|e| e.event)
                {
                    // Arrival order: stdout and stderr interleave as the guest saw them.
                    Some(Event::Stdout(bytes) | Event::Stderr(bytes)) => {
                        let keep = bytes.len().min(OUTPUT_LIMIT - output.len());
                        truncated |= keep < bytes.len();
                        output.extend_from_slice(&bytes[..keep]);
                    }
                    Some(Event::Exited(exited)) => {
                        if exited.timed_out {
                            bail!("command timed out");
                        }
                        return Ok(ExecOutput {
                            output,
                            exit_code: u32::try_from(exited.exit_code).unwrap_or(255),
                            shell_exited: exited.signal == 0 && exited.exit_code >= 0,
                            truncated: truncated || exited.output_truncated,
                        });
                    }
                    Some(Event::Started(_)) | None => {}
                }
            }
            bail!("sandbox guest ended the process stream without an exit status")
        };
        // The guest enforces the deadline; this only bounds a guest that stops
        // answering. Dropping `run` cancels the call.
        tokio::time::timeout(timeout + DEADLINE_GRACE, run)
            .await
            .context("command timed out")?
    }
}

/// A child process's stdout (read) and stdin (write) as one byte stream, for a
/// bridge such as `bruh-sandbox-guestd connect`. Shutting it down closes the
/// child's stdin (a half-close: the child still writes). Dropping it kills the
/// child's process group: spawn the command with `process_group(0)`.
pub struct ChildStream {
    child: Child,
    stdout: ChildStdout,
    /// `None` once shut down.
    stdin: Option<ChildStdin>,
}

impl ChildStream {
    /// Spawns `command` with piped stdin and stdout.
    pub fn spawn(mut command: tokio::process::Command) -> std::io::Result<Self> {
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stdin = child.stdin.take().expect("piped stdin");
        Ok(Self {
            child,
            stdout,
            stdin: Some(stdin),
        })
    }
}

impl Drop for ChildStream {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id() {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
    }
}

impl AsyncRead for ChildStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ChildStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_write(cx, buf),
            None => Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into())),
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }
    /// Tokio's `ChildStdin` does nothing on shutdown; closing the pipe is
    /// what the child sees as end of input.
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        if let Some(stdin) = self.stdin.as_mut() {
            std::task::ready!(Pin::new(stdin).poll_flush(cx))?;
        }
        self.stdin = None;
        Poll::Ready(Ok(()))
    }
}

/// A channel whose every (re)connection spawns `command` and speaks HTTP/2
/// over its stdio. A bridge that dies takes only its connection's calls with
/// it; the next call spawns a new one.
pub fn bridge(
    command: impl Fn() -> tokio::process::Command + Send + Sync + 'static,
) -> bruh_sandbox_api::client::Channel {
    use bruh_sandbox_api::client::{KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT};
    bridge_with_keepalive(command, KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT)
}

/// [`bridge`] with other keepalive timings. A connection whose ping goes
/// unanswered for `timeout` fails with its calls, so a provider that freezes
/// its guest on purpose sets `timeout` above the longest freeze: calls in
/// flight then stall through it instead of failing.
pub fn bridge_with_keepalive(
    command: impl Fn() -> tokio::process::Command + Send + Sync + 'static,
    interval: Duration,
    timeout: Duration,
) -> bruh_sandbox_api::client::Channel {
    let command = std::sync::Arc::new(command);
    bruh_sandbox_api::client::Channel::with_connector_keepalive(
        tower::service_fn(move |_: http::Uri| {
            let command = command.clone();
            async move { ChildStream::spawn(command()).map(hyper_util::rt::TokioIo::new) }
        }),
        interval,
        timeout,
    )
}
