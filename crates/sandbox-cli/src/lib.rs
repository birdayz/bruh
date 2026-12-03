//! `bruh sandbox`: a standalone client of the sandbox host and guest API
//! ([RFC 0026](../../../docs/rfcs/0026-sandbox-api.md)). Every command runs
//! against a [`Target`] and an [`Io`], so tests drive it with an in-process
//! server and in-memory streams.

pub mod args;
mod cp;
pub(crate) mod dial;
mod exec;
mod forward;
pub mod mount;
mod text;
pub mod top;

use anyhow::{Context, Result, bail};
use args::{Cli, Command, Lifecycle, OperationCommand, SnapshotCommand};
use bruh_sandbox_api::client::{Channel, Endpoint, Transport};
use bruh_sandbox_api::pb;
use bruh_sandbox_api::service::GuestServiceClient;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

/// What the commands talk to.
#[derive(Clone)]
pub enum Target {
    /// A host: every command; guest commands go through its proxy.
    Host(Channel),
    /// One guest directly: exec, shell, cp, mkdir, guest, port-forward and
    /// mount only.
    Guest(Channel),
}

/// The process's standard streams, or test doubles.
pub struct Io {
    pub stdin: Box<dyn AsyncRead + Send + Unpin>,
    pub stdout: Box<dyn AsyncWrite + Send + Unpin>,
    pub stderr: Box<dyn AsyncWrite + Send + Unpin>,
    /// stdin is a terminal: `exec -t` sizes the remote terminal from it,
    /// follows its resizes and, with `-i`, puts it in raw mode.
    pub terminal: bool,
    /// Forward SIGINT, SIGTERM and SIGHUP received during `exec -i`/`-t` to the
    /// remote process instead of dying.
    pub signals: bool,
}

impl Io {
    /// The real standard streams.
    pub fn std() -> Self {
        use std::io::IsTerminal;
        Self {
            stdin: Box::new(tokio::io::stdin()),
            stdout: Box::new(tokio::io::stdout()),
            stderr: Box::new(tokio::io::stderr()),
            terminal: std::io::stdin().is_terminal(),
            signals: true,
        }
    }
}

/// Process entrypoint shared by `bruh sandbox` and the legacy compatibility
/// binary. `args` excludes the executable and the `sandbox` subcommand.
/// Exits with the remote process's code after flushing output/restoring the tty;
/// a blocking stdin read must not hold runtime teardown open.
pub fn entry(args: impl IntoIterator<Item = std::ffi::OsString>) -> ! {
    let cli = match Cli::parse_args(
        std::iter::once(std::ffi::OsString::from("bruh sandbox")).chain(args),
    ) {
        Ok(cli) => cli,
        Err(error) => error.exit(),
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("bruh sandbox: start the runtime: {error}");
            std::process::exit(1);
        }
    };
    let code = runtime.block_on(async {
        let mut io = Io::std();
        match target(&cli) {
            Ok(target) => run(cli, target, &mut io).await,
            Err(error) => {
                eprintln!("bruh sandbox: {error:#}");
                1
            }
        }
    });
    std::process::exit(code);
}

/// Connect as the command line asks. Must be called within a Tokio runtime.
pub fn target(cli: &Cli) -> Result<Target> {
    Ok(match &cli.guest {
        Some(guest) => Target::Guest(Channel::guest(
            bruh_sandbox_api::client::socket_path(guest).context("--guest")?,
        )),
        None => Target::Host(Channel::connect(
            &Endpoint::parse(&cli.host).context("--host")?,
            Some(&cli.remote_command),
        )),
    })
}

/// Run one command; returns the process exit code. Errors are printed to
/// `io.stderr` as the Connect code and message, with exit code 1; `exec` and
/// `shell` exit with the remote process's code.
pub async fn run(cli: Cli, target: Target, io: &mut Io) -> i32 {
    let result = dispatch(cli, &target, io).await;
    let _ = io.stdout.flush().await;
    match result {
        Ok(code) => code,
        Err(error) => {
            let _ = io
                .stderr
                .write_all(format!("bruh sandbox: {}\n", describe(&error)).as_bytes())
                .await;
            let _ = io.stderr.flush().await;
            1
        }
    }
}

/// The error and its causes, each cause once: a Connect error's message often
/// already quotes its source.
fn describe(error: &anyhow::Error) -> String {
    let mut out = String::new();
    for cause in error.chain() {
        let text = cause.to_string();
        if out.contains(&text) {
            continue;
        }
        if !out.is_empty() {
            out.push_str(": ");
        }
        out.push_str(&text);
    }
    out
}

impl Target {
    fn host(&self, command: &str) -> Result<&Channel> {
        match self {
            Target::Host(channel) => Ok(channel),
            Target::Guest(_) => bail!(
                "`{command}` needs a host; with --guest only exec, shell, cp, mkdir, guest, \
                 port-forward and mount work"
            ),
        }
    }

    /// The guest service of `sandbox` (through a host), or of the guest
    /// itself (with `--guest`, where naming a sandbox is an error).
    fn guest(&self, sandbox: Option<&str>) -> Result<GuestServiceClient<Transport>> {
        match (self, sandbox) {
            (Target::Host(channel), Some(sandbox)) if !sandbox.is_empty() => {
                Ok(channel.sandbox_guest(sandbox))
            }
            (Target::Host(_), _) => bail!("name a sandbox (ID or name)"),
            (Target::Guest(channel), None | Some("")) => Ok(channel.guest_service()),
            (Target::Guest(_), Some(sandbox)) => {
                bail!("--guest talks to one guest; do not name a sandbox (got {sandbox:?})")
            }
        }
    }

    fn is_guest(&self) -> bool {
        matches!(self, Target::Guest(_))
    }
}

async fn print(io: &mut Io, text: &str) -> Result<()> {
    io.stdout.write_all(text.as_bytes()).await?;
    io.stdout.flush().await?;
    Ok(())
}

/// Print `message` as the API's JSON with `--json`, else as `text`.
async fn show<M: serde::Serialize>(
    io: &mut Io,
    json: bool,
    message: &M,
    text: impl FnOnce(&M) -> String,
) -> Result<()> {
    let out = if json {
        let mut out = serde_json::to_string_pretty(message)?;
        out.push('\n');
        out
    } else {
        text(message)
    };
    print(io, &out).await
}

fn labels(pairs: Vec<(String, String)>) -> buffa::__private::HashMap<String, String> {
    pairs.into_iter().collect()
}

async fn dispatch(cli: Cli, target: &Target, io: &mut Io) -> Result<i32> {
    let json = cli.json;
    match cli.command {
        Command::Host { check } => {
            let host = target.host("host")?;
            let response = host
                .hosts()
                .get_host(pb::GetHostRequest {
                    check,
                    ..Default::default()
                })
                .await?
                .into_owned();
            show(io, json, &response, |r| text::host(&r.host)).await?;
            Ok(if check && !response.host.check_error.is_empty() {
                1
            } else {
                0
            })
        }
        Command::Top(top_args) => top::run(top_args, target, json, io).await,
        Command::Guest { sandbox } => {
            let response = target
                .guest(sandbox.as_deref())?
                .get_guest(pb::GetGuestRequest::default())
                .await?
                .into_owned();
            show(io, json, &response, text::guest).await?;
            Ok(0)
        }
        Command::Create(create) => {
            if create.name.is_empty() {
                bail!("--name must not be empty");
            }
            create
                .validate_resource_requests()
                .map_err(anyhow::Error::msg)?;
            let host = target.host("create")?;
            if create.cpu_request.is_some()
                || create.memory_request.is_some()
                || create.disk.is_some()
            {
                let response = host
                    .hosts()
                    .get_host(pb::GetHostRequest::default())
                    .await?
                    .into_owned();
                if (create.cpu_request.is_some() || create.memory_request.is_some())
                    && !response.host.capabilities.resource_requests
                {
                    bail!(
                        "--cpu-request/--memory-request require the host's resource_requests \
                         capability (an active resource pool)"
                    );
                }
                if create.disk.is_some() {
                    if !response.host.capabilities.disk_size {
                        bail!(
                            "--disk requires the host's disk_size capability; this host does not advertise root disk sizing"
                        );
                    }
                    let firecracker = match create.runtime {
                        Some(args::Runtime::Firecracker) => true,
                        Some(args::Runtime::Gvisor) => false,
                        None => response
                            .host
                            .capabilities
                            .runtimes
                            .first()
                            .is_some_and(|runtime| *runtime == pb::Runtime::RUNTIME_FIRECRACKER),
                    };
                    if !firecracker {
                        bail!(
                            "--disk requires runtime firecracker; select --runtime firecracker explicitly"
                        );
                    }
                }
            }
            let spec = pb::SandboxSpec {
                image: create.image.unwrap_or_default(),
                platform: create.platform.unwrap_or_default(),
                resources: pb::Resources {
                    cpu_millis: create.cpu.unwrap_or_default(),
                    memory_bytes: create.memory.unwrap_or_default(),
                    disk_bytes: create.disk.unwrap_or_default(),
                    cpu_request_millis: create.cpu_request.unwrap_or_default(),
                    memory_request_bytes: create.memory_request.unwrap_or_default(),
                    pids_limit: create.pids.unwrap_or_default(),
                    ..Default::default()
                }
                .into(),
                snapshot: create.from_snapshot.unwrap_or_default(),
                // Absent: unspecified, which the host treats as none.
                network: match create.network {
                    None => pb::NetworkMode::NETWORK_MODE_UNSPECIFIED,
                    Some(args::Network::None) => pb::NetworkMode::NETWORK_MODE_NONE,
                    Some(args::Network::Full) => pb::NetworkMode::NETWORK_MODE_FULL,
                }
                .into(),
                docker: if create.docker {
                    pb::DockerEngine {
                        enabled: true,
                        storage_bytes: create.docker_storage.unwrap_or_default(),
                        ..Default::default()
                    }
                    .into()
                } else {
                    Default::default()
                },
                runtime: match create.runtime {
                    None => pb::Runtime::RUNTIME_UNSPECIFIED,
                    Some(args::Runtime::Gvisor) => pb::Runtime::RUNTIME_GVISOR,
                    Some(args::Runtime::Firecracker) => pb::Runtime::RUNTIME_FIRECRACKER,
                }
                .into(),
                ..Default::default()
            };
            let sandbox_id = create.id.unwrap_or_default();
            let name = create.name;
            let labels = labels(create.labels);
            if create.reserve_only {
                let response = host
                    .sandboxes()
                    .reserve_sandbox(pb::ReserveSandboxRequest {
                        sandbox_id,
                        name,
                        labels,
                        spec: spec.into(),
                        ..Default::default()
                    })
                    .await?
                    .into_owned();
                show(io, json, &response, |r| text::sandbox(&r.sandbox)).await?;
            } else {
                let response = host
                    .sandboxes()
                    .create_sandbox(pb::CreateSandboxRequest {
                        sandbox_id,
                        name,
                        labels,
                        spec: spec.into(),
                        ..Default::default()
                    })
                    .await?
                    .into_owned();
                let code = text::lifecycle_exit(&response.sandbox, response.operation.as_option());
                show(io, json, &response, |r| {
                    text::lifecycle(&r.sandbox, r.operation.as_option())
                })
                .await?;
                return Ok(code);
            }
            Ok(0)
        }
        Command::List {
            labels: wanted,
            all,
        } => {
            let response = target
                .host("list")?
                .sandboxes()
                .list_sandboxes(pb::ListSandboxesRequest {
                    labels: labels(wanted),
                    show_deleted: all,
                    ..Default::default()
                })
                .await?
                .into_owned();
            show(io, json, &response, |r| text::sandboxes(&r.sandboxes)).await?;
            Ok(0)
        }
        Command::Get { sandbox } => {
            let response = target
                .host("get")?
                .sandboxes()
                .get_sandbox(pb::GetSandboxRequest {
                    sandbox,
                    ..Default::default()
                })
                .await?
                .into_owned();
            show(io, json, &response, |r| text::sandbox(&r.sandbox)).await?;
            Ok(0)
        }
        Command::Delete { sandbox } => {
            let response = target
                .host("delete")?
                .sandboxes()
                .delete_sandbox(pb::DeleteSandboxRequest {
                    sandbox,
                    ..Default::default()
                })
                .await?
                .into_owned();
            let code = text::operation_exit(response.operation.as_option());
            show(io, json, &response, |r| {
                r.operation
                    .as_option()
                    .map(text::operation)
                    .unwrap_or_default()
            })
            .await?;
            Ok(code)
        }
        Command::Pause(lifecycle) => {
            self::lifecycle(target, io, json, Action::Pause, lifecycle).await
        }
        Command::Start(lifecycle) => {
            self::lifecycle(target, io, json, Action::Start, lifecycle).await
        }
        Command::Suspend(suspend) => {
            let action = Action::Suspend {
                memory: suspend.memory,
            };
            self::lifecycle(target, io, json, action, suspend.lifecycle).await
        }
        Command::Exec(exec) => {
            let (sandbox, argv) = if target.is_guest() {
                (None, exec.sandbox.into_iter().chain(exec.command).collect())
            } else {
                (exec.sandbox, exec.command)
            };
            let client = target.guest(sandbox.as_deref())?;
            let spec = exec::Spec {
                argv,
                shell: exec.shell,
                cwd: exec.cwd,
                env: exec.env,
                timeout: exec.timeout,
                interactive: exec.interactive,
                tty: exec.tty,
            };
            exec::exec(&client, spec, io).await
        }
        Command::Shell { sandbox, cwd, env } => {
            let client = target.guest(sandbox.as_deref())?;
            let spec = exec::Spec {
                argv: vec!["bash".into(), "-l".into()],
                shell: None,
                cwd,
                env,
                timeout: None,
                interactive: true,
                tty: true,
            };
            exec::exec(&client, spec, io).await
        }
        Command::Cp {
            source,
            destination,
            parents,
        } => {
            cp::cp(target, io, json, &source, &destination, parents).await?;
            Ok(0)
        }
        Command::Mkdir { mut args, parents } => {
            let path = args.pop().expect("clap requires PATH");
            let client = target.guest(args.pop().as_deref())?;
            let response = client
                .make_directory(pb::MakeDirectoryRequest {
                    path,
                    parents,
                    ..Default::default()
                })
                .await?
                .into_owned();
            show(io, json, &response, |_| String::new()).await?;
            Ok(0)
        }
        Command::Snapshot(command) => {
            let snapshots = target.host("snapshot")?.snapshots();
            match command {
                SnapshotCommand::Create { sandbox, name } => {
                    let response = snapshots
                        .create_snapshot(pb::CreateSnapshotRequest {
                            sandbox,
                            name,
                            ..Default::default()
                        })
                        .await?
                        .into_owned();
                    show(io, json, &response, |r| text::snapshot(&r.snapshot)).await?;
                }
                SnapshotCommand::List => {
                    let response = snapshots
                        .list_snapshots(pb::ListSnapshotsRequest::default())
                        .await?
                        .into_owned();
                    show(io, json, &response, |r| text::snapshots(&r.snapshots)).await?;
                }
                SnapshotCommand::Get { snapshot } => {
                    let response = snapshots
                        .get_snapshot(pb::GetSnapshotRequest {
                            snapshot,
                            ..Default::default()
                        })
                        .await?
                        .into_owned();
                    show(io, json, &response, |r| text::snapshot(&r.snapshot)).await?;
                }
                SnapshotCommand::Delete { snapshot } => {
                    let response = snapshots
                        .delete_snapshot(pb::DeleteSnapshotRequest {
                            snapshot,
                            ..Default::default()
                        })
                        .await?
                        .into_owned();
                    show(io, json, &response, |_| String::new()).await?;
                }
            }
            Ok(0)
        }
        Command::Operation(OperationCommand::Get { id }) => {
            let response = target
                .host("operation")?
                .operations()
                .get_operation(pb::GetOperationRequest {
                    operation_id: id,
                    ..Default::default()
                })
                .await?
                .into_owned();
            show(io, json, &response, |r| text::operation(&r.operation)).await?;
            Ok(0)
        }
        Command::DialStdio => {
            let Endpoint::Unix(path) = Endpoint::parse(&cli.host).context("--host")? else {
                bail!("dial-stdio relays to a host socket on this machine; --host must be a path");
            };
            let stream = bruh_sandbox_api::client::host_stream(&path).await?;
            dial::relay(stream, &mut io.stdin, &mut io.stdout).await?;
            Ok(0)
        }
        Command::PortForward { mut args } => {
            let sandbox = if target.is_guest() {
                None
            } else {
                Some(args.remove(0))
            };
            if args.is_empty() {
                bail!("name at least one port: [ADDR:]LOCAL:REMOTE");
            }
            let ports = args
                .iter()
                .map(|arg| args::forward_spec(arg).map_err(anyhow::Error::msg))
                .collect::<Result<Vec<_>>>()?;
            let client = target.guest(sandbox.as_deref())?;
            let listeners = forward::bind(&ports).await?;
            let shutdown: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
                if io.signals {
                    Box::pin(async {
                        let _ = tokio::signal::ctrl_c().await;
                    })
                } else {
                    Box::pin(std::future::pending())
                };
            forward::serve(client, listeners, io, shutdown).await?;
            Ok(0)
        }
        Command::Mount {
            source,
            mountpoint,
            read_write,
            background,
        } => {
            let source = mount::Source::parse(&source, target.is_guest())?;
            if background {
                mount::background(
                    &cli.host,
                    cli.guest.as_deref(),
                    &cli.remote_command,
                    &source,
                    &mountpoint,
                    read_write,
                    io,
                )
                .await?;
            } else {
                let client = target.guest(source.sandbox.as_deref())?;
                mount::foreground(&client, &source, &mountpoint, read_write, io).await?;
            }
            Ok(0)
        }
        Command::Umount { mountpoint } => {
            bruh_sandbox_api::mount::unmount(&mountpoint).await?;
            Ok(0)
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Pause,
    Start,
    Suspend { memory: bool },
}

/// Pause, start or suspend. The request ID is chosen here when absent, so a
/// caller whose call failed in an uncertain way can still look it up.
async fn lifecycle(
    target: &Target,
    io: &mut Io,
    json: bool,
    action: Action,
    request: Lifecycle,
) -> Result<i32> {
    let sandboxes = target.host("lifecycle")?.sandboxes();
    let request_id = request
        .request_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let Lifecycle {
        sandbox,
        expected_revision,
        ..
    } = request;
    let result: Result<pb::StartSandboxResponse, connectrpc::ConnectError> = async {
        Ok(match action {
            Action::Pause => {
                let response = sandboxes
                    .pause_sandbox(pb::PauseSandboxRequest {
                        sandbox,
                        request_id: request_id.clone(),
                        expected_revision,
                        ..Default::default()
                    })
                    .await?
                    .into_owned();
                pb::StartSandboxResponse {
                    sandbox: response.sandbox,
                    operation: response.operation,
                    ..Default::default()
                }
            }
            Action::Start => sandboxes
                .start_sandbox(pb::StartSandboxRequest {
                    sandbox,
                    request_id: request_id.clone(),
                    expected_revision,
                    ..Default::default()
                })
                .await?
                .into_owned(),
            Action::Suspend { memory } => {
                let response = sandboxes
                    .suspend_sandbox(pb::SuspendSandboxRequest {
                        sandbox,
                        request_id: request_id.clone(),
                        expected_revision,
                        mode: match memory {
                            true => pb::SuspendMode::SUSPEND_MODE_MEMORY,
                            false => pb::SuspendMode::SUSPEND_MODE_UNSPECIFIED,
                        }
                        .into(),
                        ..Default::default()
                    })
                    .await?
                    .into_owned();
                pb::StartSandboxResponse {
                    sandbox: response.sandbox,
                    operation: response.operation,
                    ..Default::default()
                }
            }
        })
    }
    .await;
    match result {
        Ok(response) => {
            let code = text::lifecycle_exit(&response.sandbox, response.operation.as_option());
            show(io, json, &response, |r| {
                text::lifecycle(&r.sandbox, r.operation.as_option())
            })
            .await?;
            Ok(code)
        }
        Err(error) => bail!(
            "{}\n(operation {request_id}; look up its outcome with \
             `bruh sandbox operation get {request_id}`)",
            describe(&anyhow::Error::new(error))
        ),
    }
}

#[cfg(test)]
mod tests;
