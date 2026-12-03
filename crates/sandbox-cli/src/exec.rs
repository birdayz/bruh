//! `exec` and `shell`: a process in a sandbox, its output on ours, its exit
//! code as ours.
//!
//! Without `-i` or `-t` the command goes through `Run` (stdin empty), which
//! also works over HTTP/1.1. `-i` streams stdin through `Exec`; `-t` asks for
//! a pseudo-terminal and, when stdin is a terminal and `-i` is given, puts it in
//! raw mode so every key — Ctrl-C included — reaches the remote process. The
//! terminal is restored on every way out, panics included, before anything
//! else is printed.

use crate::Io;
use anyhow::{Context, Result, bail};
use bruh_sandbox_api::client::Transport;
use bruh_sandbox_api::pb;
use bruh_sandbox_api::service::GuestServiceClient;
use pb::__buffa::oneof::exec_request::Input;
use pb::__buffa::oneof::process_event::Event;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::signal::unix::{Signal, SignalKind, signal};

/// stdin is read and sent in pieces of at most this size.
const CHUNK: usize = 64 * 1024;

pub struct Spec {
    pub argv: Vec<String>,
    pub shell: Option<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub timeout: Option<Duration>,
    pub interactive: bool,
    pub tty: bool,
}

/// The local exit code for a remote exit: its code, 128 + signal when killed.
pub fn exit_code(exited: &pb::ProcessExited) -> i32 {
    let code = if exited.signal != 0 && exited.exit_code == 0 {
        128 + exited.signal
    } else {
        exited.exit_code
    };
    code.clamp(0, 255)
}

fn terminal_size(io: &Io) -> pb::TerminalSize {
    let (columns, rows) = if io.terminal {
        crossterm::terminal::size().unwrap_or((80, 24))
    } else {
        (80, 24)
    };
    pb::TerminalSize {
        rows: rows.into(),
        columns: columns.into(),
        term: std::env::var("TERM").unwrap_or_default(),
        ..Default::default()
    }
}

/// Puts the terminal in raw mode for its lifetime.
struct RawMode;

impl RawMode {
    fn enable() -> Result<Self> {
        crossterm::terminal::enable_raw_mode().context("put the terminal in raw mode")?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

pub async fn exec(client: &GuestServiceClient<Transport>, spec: Spec, io: &mut Io) -> Result<i32> {
    if spec.shell.is_some() && !spec.argv.is_empty() {
        bail!("give either --shell or a command, not both");
    }
    if spec.shell.is_none() && spec.argv.is_empty() {
        bail!("no command: exec SB [OPTIONS] -- CMD...");
    }
    let mut process = pb::ProcessSpec {
        argv: spec.argv,
        shell: spec.shell.unwrap_or_default(),
        working_directory: spec.cwd.unwrap_or_default(),
        environment: spec.env.into_iter().collect(),
        timeout_ms: spec
            .timeout
            .map(|t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or_default(),
        ..Default::default()
    };
    let exited = if spec.interactive || spec.tty {
        if spec.tty {
            process.terminal = terminal_size(io).into();
        }
        let raw = spec.tty && spec.interactive && io.terminal;
        let _raw = if raw { Some(RawMode::enable()?) } else { None };
        interactive(client, process, spec.interactive, spec.tty, io).await?
    } else {
        run(client, process, io).await?
    };
    let Some(exited) = exited else {
        bail!("the process stream ended without an exit status");
    };
    if exited.timed_out {
        note(io, "the process timed out and was killed").await;
    }
    if exited.output_truncated {
        note(io, "output was truncated").await;
    }
    Ok(exit_code(&exited))
}

async fn note(io: &mut Io, message: &str) {
    let _ = io
        .stderr
        .write_all(format!("bruh-sandbox: {message}\n").as_bytes())
        .await;
    let _ = io.stderr.flush().await;
}

async fn write(out: &mut (dyn AsyncWrite + Send + Unpin), data: &[u8]) -> Result<()> {
    out.write_all(data).await?;
    out.flush().await?;
    Ok(())
}

/// Forward one event; the exit status when it is the last.
async fn event(
    event: Option<Event>,
    stdout: &mut (dyn AsyncWrite + Send + Unpin),
    stderr: &mut (dyn AsyncWrite + Send + Unpin),
) -> Result<Option<pb::ProcessExited>> {
    match event {
        Some(Event::Stdout(data)) => write(stdout, &data).await?,
        Some(Event::Stderr(data)) => write(stderr, &data).await?,
        Some(Event::Exited(exited)) => return Ok(Some(*exited)),
        Some(Event::Started(_)) | None => {}
    }
    Ok(None)
}

async fn run(
    client: &GuestServiceClient<Transport>,
    process: pb::ProcessSpec,
    io: &mut Io,
) -> Result<Option<pb::ProcessExited>> {
    let mut stream = client
        .run(pb::RunRequest {
            process: process.into(),
            ..Default::default()
        })
        .await?;
    while let Some(message) = stream.message().await? {
        let response: pb::RunResponse = message.to_owned_message();
        let event_ = response.event.into_option().and_then(|e| e.event);
        if let Some(exited) = event(event_, &mut *io.stdout, &mut *io.stderr).await? {
            return Ok(Some(exited));
        }
    }
    Ok(None)
}

fn listen(kind: SignalKind, wanted: bool) -> Result<Option<Signal>> {
    if !wanted {
        return Ok(None);
    }
    Ok(Some(signal(kind).context("listen for a signal")?))
}

async fn next(signal: &mut Option<Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
    }
}

fn request(input: Input) -> pb::ExecRequest {
    pb::ExecRequest {
        input: Some(input),
        ..Default::default()
    }
}

async fn interactive(
    client: &GuestServiceClient<Transport>,
    process: pb::ProcessSpec,
    forward_stdin: bool,
    tty: bool,
    io: &mut Io,
) -> Result<Option<pb::ProcessExited>> {
    let Io {
        stdin,
        stdout,
        stderr,
        terminal,
        signals,
    } = io;

    // Listening replaces the signals' default action for the rest of the
    // process, so something must react to them until the process ends.
    let mut winch = listen(SignalKind::window_change(), tty && *terminal)?;
    let mut interrupt = listen(SignalKind::interrupt(), *signals)?;
    let mut terminate = listen(SignalKind::terminate(), *signals)?;
    let mut hangup = listen(SignalKind::hangup(), *signals)?;
    let terminal = *terminal;

    let mut call = client.exec().await?;
    call.send(request(Input::Start(Box::new(process)))).await?;
    let (mut tx, mut rx) = call.into_split();

    // Stdin, resizes and signals go up. Once stdin has ended the request
    // stream is half-closed and nothing more can be sent: a signal then
    // abandons the call, which kills the remote process, and is returned.
    // Otherwise it finishes only if sending fails, and the response stream
    // reports why.
    let pump = async {
        let mut buffer = vec![0u8; CHUNK];
        let mut reading = forward_stdin;
        let mut open = true;
        loop {
            let input = tokio::select! {
                read = stdin.read(&mut buffer), if reading => match read {
                    Ok(0) | Err(_) => {
                        // Half-close: the remote stdin sees end of file.
                        tx.close_send();
                        reading = false;
                        open = false;
                        continue;
                    }
                    Ok(n) => Input::Stdin(buffer[..n].to_vec()),
                },
                _ = next(&mut winch), if open => {
                    let mut size = pb::TerminalSize::default();
                    if terminal && let Ok((columns, rows)) = crossterm::terminal::size() {
                        size.columns = columns.into();
                        size.rows = rows.into();
                    }
                    Input::Resize(Box::new(size))
                }
                _ = next(&mut interrupt) => if open { Input::Signal(2) } else { return Some(2) },
                _ = next(&mut terminate) => if open { Input::Signal(15) } else { return Some(15) },
                _ = next(&mut hangup) => if open { Input::Signal(1) } else { return Some(1) },
            };
            if tx.send(request(input)).await.is_err() {
                return None;
            }
        }
    };

    let output = async {
        while let Some(message) = rx.message().await? {
            let response: pb::ExecResponse = message.to_owned_message();
            let event_ = response.event.into_option().and_then(|e| e.event);
            if let Some(exited) = event(event_, &mut **stdout, &mut **stderr).await? {
                return Ok(Some(exited));
            }
        }
        Ok::<_, anyhow::Error>(None)
    };

    tokio::pin!(pump, output);
    let mut pumping = true;
    loop {
        tokio::select! {
            result = &mut output => return result,
            abandoned = &mut pump, if pumping => match abandoned {
                // Returning drops the call: the guest kills the process.
                Some(signal) => {
                    return Ok(Some(pb::ProcessExited {
                        exit_code: 128 + signal,
                        signal,
                        ..Default::default()
                    }));
                }
                None => pumping = false,
            },
        }
    }
}
