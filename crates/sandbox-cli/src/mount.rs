//! `mount`: sshfs here, an SFTP server in the sandbox, bridged by
//! [`bruh_sandbox_api::mount`]. In the foreground the command lasts as long
//! as the mount; `--background` starts the same command detached and returns
//! once the mount is there.

use crate::Io;
use anyhow::{Context, Result, bail};
use bruh_sandbox_api::client::Transport;
use bruh_sandbox_api::mount::Mounted;
use bruh_sandbox_api::service::GuestServiceClient;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Set for the command `--background` starts.
const CHILD: &str = "BRUH_SANDBOX_MOUNT_BACKGROUND";

/// How long `--background` waits for the mount to appear.
const READY_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq)]
pub struct Source {
    pub sandbox: Option<String>,
    pub path: String,
}

impl Source {
    /// `SB[:PATH]`, or with `--guest` `[:PATH]`; PATH defaults to /workspace.
    pub fn parse(text: &str, guest: bool) -> Result<Self> {
        let (sandbox, path) = match text.split_once(':') {
            Some((sandbox, path)) => (sandbox, path),
            None if guest && text.starts_with('/') => ("", text),
            None => (text, ""),
        };
        let path = if path.is_empty() { "/workspace" } else { path };
        if !path.starts_with('/') {
            bail!("the sandbox path must be absolute, got {path:?}");
        }
        let sandbox = match (guest, sandbox) {
            (true, "") => None,
            (true, sandbox) => {
                bail!("--guest talks to one guest; do not name a sandbox (got {sandbox:?})")
            }
            (false, "") => bail!("name a sandbox: SB[:PATH]"),
            (false, sandbox) => Some(sandbox.to_string()),
        };
        Ok(Self {
            sandbox,
            path: path.to_string(),
        })
    }

    fn label(&self) -> String {
        format!(
            "bruh-sandbox:{}:{}",
            self.sandbox.as_deref().unwrap_or("guest"),
            self.path
        )
    }
}

/// `mountpoint` made absolute with its parent canonical, then checked (and
/// created if missing) by [`bruh_sandbox_api::mount::prepare_directory`]:
/// an empty directory of this user's that nobody else can write.
fn prepare(mountpoint: &Path) -> Result<PathBuf> {
    prepare_in(mountpoint, std::env::current_dir)
}

/// [`prepare`], a relative `mountpoint` being relative to `cwd()`.
pub(crate) fn prepare_in(
    mountpoint: &Path,
    cwd: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<PathBuf> {
    let absolute = if mountpoint.is_absolute() {
        mountpoint.to_path_buf()
    } else {
        cwd()?.join(mountpoint)
    };
    let name = absolute
        .file_name()
        .with_context(|| format!("mount point {} names no directory", mountpoint.display()))?;
    let parent = absolute.parent().unwrap_or(Path::new("/"));
    let parent = std::fs::canonicalize(parent)
        .with_context(|| format!("mount point {}", mountpoint.display()))?;
    bruh_sandbox_api::mount::prepare_directory(&parent.join(name))
        .with_context(|| format!("mount point {}", mountpoint.display()))
}

/// Whether our mount of `source` is at `mountpoint`.
fn mounted(mountpoint: &Path, source: &Source) -> bool {
    bruh_sandbox_api::mount::mounted(mountpoint)
        .ok()
        .flatten()
        .is_some_and(|mount| ours(&mount, source))
}

/// Whether `mount` is our sshfs mount of `source`, not another file system
/// at the same place.
pub(crate) fn ours(mount: &Mounted, source: &Source) -> bool {
    mount.kind.starts_with("fuse")
        && mount.source == bruh_sandbox_api::mount::fsname(&source.label())
}

/// Whether anything is mounted at `mountpoint`.
fn anything_mounted(mountpoint: &Path) -> bool {
    bruh_sandbox_api::mount::mounted(mountpoint)
        .ok()
        .flatten()
        .is_some()
}

async fn wait_mounted(mountpoint: &Path, source: &Source) {
    while !mounted(mountpoint, source) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn say(io: &mut Io, text: &str) {
    let _ = io
        .stderr
        .write_all(format!("bruh sandbox: {text}\n").as_bytes())
        .await;
    let _ = io.stderr.flush().await;
}

pub async fn foreground(
    client: &GuestServiceClient<Transport>,
    source: &Source,
    mountpoint: &Path,
    read_write: bool,
    io: &mut Io,
) -> Result<()> {
    let mountpoint = prepare(mountpoint)?;
    let child = bruh_sandbox_api::mount::sshfs_command(
        &source.label(),
        &source.path,
        &mountpoint,
        !read_write,
    )
    .spawn()
    .context("run sshfs (is it installed?)")?;
    // Valid for `stop` until `bridge` ends: `run` reaps sshfs only then.
    let sshfs = child.id();
    let Io {
        stderr, signals, ..
    } = io;
    let bridge =
        bruh_sandbox_api::mount::run(client, child, &source.path, !read_write, &mut **stderr);
    tokio::pin!(bridge);
    let ready = wait_mounted(&mountpoint, source);
    tokio::pin!(ready);
    let mut announced = false;
    let mut stopped = false;
    loop {
        let interrupt = async {
            if *signals {
                let _ = tokio::signal::ctrl_c().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            result = &mut bridge => {
                if anything_mounted(&mountpoint) && mounted(&mountpoint, source) {
                    // sshfs died without unmounting: do not leave it stale.
                    let _ = bruh_sandbox_api::mount::unmount(&mountpoint).await;
                }
                // sshfs stopped on Ctrl-C fails, as asked and said.
                return if stopped { Ok(()) } else { result };
            }
            () = &mut ready, if !announced => {
                announced = true;
                let background = std::env::var_os(CHILD).is_some();
                if let Some(line) = announcement(source, &mountpoint, read_write, background) {
                    // `bridge` holds `io.stderr`; write past it, ignoring a
                    // closed stderr.
                    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
                }
            }
            () = interrupt => {
                let mounted = mounted(&mountpoint, source);
                stopped |= stop(&mountpoint, mounted, sshfs, &mut std::io::stderr()).await;
            }
        }
    }
}

/// What a foreground mount says once it is there; nothing for the command
/// `--background` starts, which announces it itself, with the PID.
pub(crate) fn announcement(
    source: &Source,
    mountpoint: &Path,
    read_write: bool,
    background: bool,
) -> Option<String> {
    (!background).then(|| {
        format!(
            "bruh sandbox: mounted {} at {}{}; Ctrl-C or `bruh sandbox umount {}` ends it\n",
            source.label().trim_start_matches("bruh-sandbox:"),
            mountpoint.display(),
            if read_write { "" } else { " read-only" },
            mountpoint.display()
        )
    })
}

/// Ctrl-C on a foreground mount: unmount it, which ends sshfs (process
/// `sshfs`, not yet reaped). A mount that will not unmount (busy: a shell in
/// it, an open file) is reported on `out`, and sshfs is stopped instead: its
/// exit detaches the mount lazily. Not yet `mounted`, sshfs is just stopped.
/// Returns whether sshfs was stopped.
pub(crate) async fn stop(
    mountpoint: &Path,
    mounted: bool,
    sshfs: Option<u32>,
    out: &mut (dyn std::io::Write + Send),
) -> bool {
    if mounted {
        let Err(error) = bruh_sandbox_api::mount::unmount(mountpoint).await else {
            return false;
        };
        let _ = writeln!(
            out,
            "bruh sandbox: cannot unmount {} ({error:#}); stopping sshfs, which detaches it lazily",
            mountpoint.display()
        );
    }
    if let Some(pid) = sshfs.and_then(|pid| libc::pid_t::try_from(pid).ok()) {
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    true
}

/// Arguments for the foreground bridge re-exec, preserving the `sandbox`
/// resource prefix when the executable is the main `bruh` binary. The legacy
/// compatibility binary still accepts the same arguments without that prefix.
pub(crate) fn background_args(
    canonical: bool,
    host: &str,
    guest: Option<&str>,
    remote_command: &str,
    source: &Source,
    mountpoint: &Path,
    read_write: bool,
) -> Vec<OsString> {
    let mut args = Vec::new();
    if canonical {
        args.push("sandbox".into());
    }
    match guest {
        Some(guest) => args.extend(["--guest", guest].map(OsString::from)),
        None => {
            args.extend(["--host", host, "--remote-command", remote_command].map(OsString::from))
        }
    }
    args.push("mount".into());
    args.push(
        format!(
            "{}:{}",
            source.sandbox.as_deref().unwrap_or(""),
            source.path
        )
        .into(),
    );
    args.push(mountpoint.into());
    if read_write {
        args.push("--read-write".into());
    }
    args
}

/// Start `bruh sandbox mount` again in a new session, without
/// `--background`, and return once its mount is there. Its stderr is shown
/// as it arrives until then; a mount not ready in time is stopped.
#[allow(clippy::too_many_arguments)]
pub async fn background(
    host: &str,
    guest: Option<&str>,
    remote_command: &str,
    source: &Source,
    mountpoint: &Path,
    read_write: bool,
    io: &mut Io,
) -> Result<()> {
    let mountpoint = prepare(mountpoint)?;
    let mut command =
        tokio::process::Command::new(std::env::current_exe().context("find this executable")?);
    command.args(background_args(
        std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("sandbox")),
        host,
        guest,
        remote_command,
        source,
        &mountpoint,
        read_write,
    ));
    command
        .env(CHILD, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    // A session of its own: the terminal's signals and hangup are not its.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .context("start the mount in the background")?;
    let pid = child.id().unwrap_or_default();
    let startup = watch(
        &mut child,
        wait_mounted(&mountpoint, source),
        tokio::time::sleep(READY_TIMEOUT),
        &mut *io.stderr,
    )
    .await?;
    match startup {
        Startup::Ready => {
            say(
                io,
                &format!(
                    "mounted {} at {}{} (pid {pid}); `bruh sandbox umount {}` ends it",
                    source.label().trim_start_matches("bruh-sandbox:"),
                    mountpoint.display(),
                    if read_write { "" } else { " read-only" },
                    mountpoint.display()
                ),
            )
            .await;
            Ok(())
        }
        Startup::TimedOut { said } => {
            if anything_mounted(&mountpoint) {
                let _ = bruh_sandbox_api::mount::unmount(&mountpoint).await;
            }
            bail!(
                "the mount was not ready after {READY_TIMEOUT:?}{}",
                if said {
                    " (its messages are above)"
                } else {
                    ""
                }
            )
        }
    }
}

/// How a mount started in the background came up.
#[derive(Debug, PartialEq)]
pub(crate) enum Startup {
    Ready,
    /// Not `ready` by the deadline: the command was killed and reaped.
    TimedOut {
        /// It had written something, shown above.
        said: bool,
    },
}

/// Show what the `--background` command `child` writes to its piped stderr
/// on `out` as it arrives, until `ready`: sshfs's and the SFTP server's
/// complaints, which afterwards have nobody to tell. The command ending
/// first is an error; at `deadline` it is killed.
pub(crate) async fn watch(
    child: &mut tokio::process::Child,
    ready: impl Future<Output = ()>,
    deadline: impl Future<Output = ()>,
    out: &mut (dyn AsyncWrite + Send + Unpin),
) -> Result<Startup> {
    let mut stderr = child.stderr.take().context("stderr")?;
    let mut said = false;
    let mut buffer = [0u8; 4096];
    let mut reading = true;
    tokio::pin!(ready, deadline);
    loop {
        tokio::select! {
            () = &mut ready => return Ok(Startup::Ready),
            () = &mut deadline => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Ok(Startup::TimedOut { said });
            }
            read = stderr.read(&mut buffer), if reading => match read {
                Ok(0) | Err(_) => reading = false,
                Ok(n) => {
                    said = true;
                    let _ = out.write_all(&buffer[..n]).await;
                    let _ = out.flush().await;
                }
            },
            status = child.wait() => {
                let mut rest = Vec::new();
                let _ = stderr.read_to_end(&mut rest).await;
                let _ = out.write_all(&rest).await;
                bail!("the mount ended before it was ready ({})", status?);
            }
        }
    }
}
