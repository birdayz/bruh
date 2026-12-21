use anyhow::{Context, Result, bail};
use bruh_sandbox_guestd::guest::Gate;
use std::{
    os::{fd::AsFd, unix::process::ExitStatusExt},
    path::PathBuf,
};

mod docker;
mod init;
mod local;
mod ready;
mod vm;

const USAGE: &str = "usage: bruh-sandbox-guestd serve [--ready-fd N] [--vsock PORT | GUEST_SOCKET], init [--ready-fd N] [--docker [--docker-storage BYTES]] [--vsock PORT | GUEST_SOCKET], connect [SOCKET], or serve-http [IP:port]";

fn main() -> Result<()> {
    // A microVM's kernel starts the initramfs's `/init` as PID 1 (hostd's
    // README, "Firecracker runtime"); its arguments are the kernel's.
    if std::process::id() == 1 && std::env::args_os().next().as_deref() == Some("/init".as_ref()) {
        vm::stage1();
    }
    let mut args = std::env::args().skip(1);
    let action = args.next().unwrap_or_else(|| "serve".into());
    if action == vm::STAGE2 {
        vm::stage2();
    }
    if action == "serve-http" {
        let listen: std::net::SocketAddr = args
            .next()
            .unwrap_or_else(|| "127.0.0.1:8080".into())
            .parse()?;
        if args.next().is_some() {
            bail!(
                "usage: bruh-sandbox-guestd serve-http [IP:port]; set BRUH_SANDBOX_TOKEN_FILE or BRUH_SANDBOX_TOKEN"
            );
        }
        let (token, identity) = read_http_credentials()?;
        return tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?
            .block_on(serve_http(listen, token, identity));
    }
    let mut args = args.peekable();
    let ready = if args.peek().map(String::as_str) == Some(ready::FLAG)
        && matches!(action.as_str(), "serve" | "init")
    {
        args.next();
        Some(ready::claim(&args.next().context(USAGE)?)?)
    } else {
        None
    };
    if action == "init" {
        let options = init::Options::parse(args).context(USAGE)?;
        let status = init::run(options, ready)?;
        std::process::exit(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
        );
    }
    let listen = match args.next() {
        Some(flag) if flag == "--vsock" && action == "serve" => {
            let port = args.next().context(USAGE)?;
            init::Listen::Vsock(
                port.parse()
                    .with_context(|| format!("invalid port {port:?}"))?,
            )
        }
        Some(path) => init::Listen::Socket(path.into()),
        None => init::Listen::Socket(bruh_sandbox_api::GUEST_SOCKET.into()),
    };
    if args.next().is_some() {
        bail!(USAGE);
    }
    match (action.as_str(), listen) {
        ("connect", init::Listen::Socket(socket)) => bridge(socket),
        ("serve", listen) => tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?
            .block_on(serve(listen, ready)),
        _ => bail!(USAGE),
    }
}

fn read_http_credentials() -> Result<(String, Option<PathBuf>)> {
    let token_file = std::env::var_os("BRUH_SANDBOX_TOKEN_FILE");
    let token_env = std::env::var("BRUH_SANDBOX_TOKEN").ok();
    let identity = std::env::var_os("BRUH_SANDBOX_ACTOR_UID_FILE").map(PathBuf::from);
    // Remove these before spawning the multi-threaded runtime or any workload
    // children so processes started via GuestService never inherit them, and
    // mark the daemon non-dumpable so unprivileged same-UID workloads cannot
    // inspect /proc/<pid>/environ or memory even if file capabilities are
    // suppressed. main() has not built the Tokio runtime yet, so only one
    // thread runs.
    unsafe {
        std::env::remove_var("BRUH_SANDBOX_TOKEN");
        std::env::remove_var("BRUH_SANDBOX_TOKEN_FILE");
        std::env::remove_var("BRUH_SANDBOX_ACTOR_UID_FILE");
        if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error()).context("disable process dumpability");
        }
    }
    let token = match (token_file, token_env) {
        (Some(path), None) => {
            use std::io::Read;
            let mut bytes = Vec::new();
            std::fs::File::open(path)
                .context("read sandbox token file")?
                .take(8193)
                .read_to_end(&mut bytes)
                .context("read sandbox token file")?;
            if bytes.len() > 8192 {
                bail!("sandbox token file exceeds 8 KiB");
            }
            String::from_utf8(bytes)?.trim().to_owned()
        }
        (None, Some(token)) => token,
        _ => bail!("set exactly one of BRUH_SANDBOX_TOKEN_FILE or BRUH_SANDBOX_TOKEN"),
    };
    Ok((token, identity))
}

async fn serve_http(
    listen: std::net::SocketAddr,
    token: String,
    identity: Option<PathBuf>,
) -> Result<()> {
    let app = bruh_sandbox_guestd::network::router_with_identity(token, identity)?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    // Dropping the server future on termination closes network sessions and
    // their active calls; do not wait forever for open streams.
    tokio::select! {
        result = axum::serve(listener, app) => result.context("sandbox HTTP server"),
        _ = term.recv() => Ok(()),
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

fn bridge(socket: PathBuf) -> Result<()> {
    let mut reader =
        std::os::unix::net::UnixStream::connect(socket).context("connect to sandbox supervisor")?;
    let mut writer = reader.try_clone()?;
    // Use unbuffered descriptors, not line-buffered stdout. No Tokio stdin task:
    // a blocking stdin read would prevent runtime shutdown when the peer closes.
    let mut stdin = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let mut stdout = std::fs::File::from(std::io::stdout().as_fd().try_clone_to_owned()?);
    std::thread::spawn(move || {
        let _ = pump(&mut stdin, &mut writer);
        let _ = writer.shutdown(std::net::Shutdown::Both);
    });
    let result = pump(&mut reader, &mut stdout);
    let _ = reader.shutdown(std::net::Shutdown::Both);
    // The helper is a process, not a library: an outstanding stdin thread ends
    // with it. Either side closing therefore terminates the connection promptly.
    result?;
    Ok(())
}

fn pump(reader: &mut impl std::io::Read, writer: &mut impl std::io::Write) -> std::io::Result<()> {
    // A small explicit buffer avoids platform-specific splice behavior between
    // sockets and pipes, and forwards small control frames without batching.
    let mut bytes = [0; 64 * 1024];
    loop {
        let n = match reader.read(&mut bytes) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(());
        }
        writer.write_all(&bytes[..n])?;
    }
}

async fn serve(listen: init::Listen, ready: Option<std::os::fd::OwnedFd>) -> Result<()> {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let socket = match listen {
        init::Listen::Socket(socket) => socket,
        init::Listen::Vsock(port) => {
            // Listening is readiness: hostd's first CONNECT to the port
            // succeeds only now (and, with an engine, only once it answers).
            let listener = bruh_sandbox_guestd::vsock::Listener::bind(port)
                .with_context(|| format!("listen on vsock port {port}"))?;
            if let Some(ready) = ready {
                ready::signal(ready);
            }
            bruh_sandbox_guestd::guest::serve(&listener, Gate::new(), async move {
                tokio::select! {
                    _ = term.recv() => {},
                    _ = tokio::signal::ctrl_c() => {},
                }
            })
            .await;
            return Ok(());
        }
    };
    serve_ready(socket, ready, async move {
        tokio::select! {
            _ = term.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    })
    .await
}

#[cfg(test)]
async fn serve_until(
    socket: PathBuf,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    serve_ready(socket, None, shutdown).await
}

async fn serve_ready(
    socket: PathBuf,
    ready: Option<std::os::fd::OwnedFd>,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    let listener = local::Listener::bind(&socket).await?;
    // Listening: connections queue in the backlog until the accept loop runs.
    if let Some(ready) = ready {
        ready::signal(ready);
    }
    let gate = Gate::new();
    // Returns once connections are closed, processes told to stop and their
    // cleanup (process groups dead, blocking file work returned) finished.
    bruh_sandbox_guestd::guest::serve(&listener.listener, gate, shutdown).await;
    drop(listener);
    Ok(())
}

#[cfg(test)]
#[path = "local_tests.rs"]
mod tests;
