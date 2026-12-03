//! Mounts without an API: `sshfs -o passive` on this machine, its stdin and
//! stdout bridged to an `Exec` of the image's SFTP server inside the sandbox
//! ([RFC 0026](../../../docs/rfcs/0026-sandbox-api.md), "Mounts").

use crate::client::Transport;
use crate::pb;
use crate::service::GuestServiceClient;
use anyhow::{Context, Result, bail};
use pb::__buffa::oneof::exec_request::Input;
use pb::__buffa::oneof::process_event::Event;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Where images keep an SFTP server, tried in order: Debian and Ubuntu,
/// Alpine, Arch and openSUSE, Fedora and RHEL, then others. After these, any
/// `sftp-server` on the image's `PATH`.
pub const SFTP_SERVERS: [&str; 5] = [
    "/usr/lib/openssh/sftp-server",
    "/usr/lib/ssh/sftp-server",
    "/usr/libexec/openssh/sftp-server",
    "/usr/libexec/sftp-server",
    "/usr/lib/sftp-server",
];

const CHUNK: usize = 64 * 1024;

/// `sshfs` in the foreground (it must keep its stdio), in passive mode (the
/// SFTP session is its stdin and stdout), with [`sshfs_args`]. stdin, stdout
/// and stderr are piped for [`run`]; it leads a process group of its own, so
/// a terminal's Ctrl-C reaches the caller, which unmounts, rather than
/// killing sshfs with the mount in place.
pub fn sshfs_command(
    source: &str,
    remote_path: &str,
    mountpoint: &Path,
    read_only: bool,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("sshfs");
    command
        .args(sshfs_args(source, remote_path, mountpoint, read_only))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    command
}

/// The arguments of every sandbox mount's `sshfs`. A sandbox is not trusted
/// with this machine: its symlinks are kept inside the mount, its files
/// cannot be devices, setuid or executed, permissions are checked here, and
/// everything is owned by this user. Nothing is cached, so changes inside the
/// sandbox show at once. `source` is the `fsname` the mount table shows;
/// commas and whitespace in it become `_`.
pub fn sshfs_args(
    source: &str,
    remote_path: &str,
    mountpoint: &Path,
    read_only: bool,
) -> Vec<std::ffi::OsString> {
    let source = fsname(source);
    let options = format!(
        "passive,contain_symlinks,nodev,nosuid,noexec,default_permissions,dir_cache=no,\
         entry_timeout=0,attr_timeout=0,negative_timeout=0,uid={},gid={},fsname={source},{}",
        unsafe { libc::geteuid() },
        unsafe { libc::getegid() },
        if read_only { "ro" } else { "rw" }
    );
    vec![
        "-f".into(),
        "-o".into(),
        options.into(),
        format!("sandbox:{remote_path}").into(),
        mountpoint.into(),
    ]
}

/// The `fsname` [`sshfs_args`] gives `source`, as the mount table shows it:
/// commas and whitespace, which would end the option or the field, become `_`.
pub fn fsname(source: &str) -> String {
    source
        .chars()
        .map(|c| {
            if c == ',' || c == '\\' || c.is_whitespace() {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// A mount found in `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mounted {
    pub id: u64,
    /// The file system type, e.g. `fuse.sshfs`.
    pub kind: String,
    /// The `fsname`.
    pub source: String,
}

/// The topmost mount at exactly `path`, if any.
pub fn mounted(path: &Path) -> Result<Option<Mounted>> {
    Ok(parse_mountinfo(
        &std::fs::read_to_string("/proc/self/mountinfo")
            .context("mount inspection requires Linux /proc/self/mountinfo")?,
        path,
    ))
}

/// Undo mountinfo's octal escapes (`\040` for a space).
fn unescape(field: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut rest = field.as_bytes();
    while !rest.is_empty() {
        if rest.len() >= 4
            && rest[0] == b'\\'
            && rest[1..4].iter().all(|b| (b'0'..=b'7').contains(b))
        {
            let digit = |k: usize| u16::from(rest[k] - b'0');
            bytes.push((digit(1) * 64 + digit(2) * 8 + digit(3)) as u8);
            rest = &rest[4..];
        } else {
            bytes.push(rest[0]);
            rest = &rest[1..];
        }
    }
    bytes
}

/// The last (topmost) mount at exactly `path` in mountinfo text.
pub fn parse_mountinfo(text: &str, path: &Path) -> Option<Mounted> {
    use std::os::unix::ffi::OsStrExt;
    text.lines()
        .filter_map(|line| {
            let (before, after) = line.split_once(" - ")?;
            let fields: Vec<_> = before.split_whitespace().collect();
            let tail: Vec<_> = after.split_whitespace().collect();
            if unescape(fields.get(4)?) != path.as_os_str().as_bytes() {
                return None;
            }
            Some(Mounted {
                id: fields.first()?.parse().ok()?,
                kind: tail.first()?.to_string(),
                source: String::from_utf8(unescape(tail.get(1)?)).ok()?,
            })
        })
        .next_back()
}

/// Make `path` a safe place to mount a sandbox: absolute and canonical (no
/// symlinked parents or dot components), a directory of this user's that
/// nobody else can write, empty, and with nothing mounted on it. A missing
/// directory is created (mode 0700). Returns the canonical path.
pub fn prepare_directory(path: &Path) -> Result<std::path::PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if !path.is_absolute() {
        bail!("mountpoint must be an absolute path");
    }
    if mounted(path)?.is_some() {
        bail!("mountpoint already contains a mounted filesystem");
    }
    // Checked before anything is created: through a symlinked parent the
    // directory would be created somewhere else.
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        bail!("mountpoint must name a directory");
    };
    let canonical = parent
        .canonicalize()
        .with_context(|| format!("mountpoint parent {}", parent.display()))?
        .join(name);
    if canonical != path {
        bail!(
            "mountpoint must be canonical (no symlink parents or dot components): {}",
            canonical.display()
        );
    }
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        result => {
            result?;
        }
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        bail!(
            "mountpoint must be a directory owned by this user, not a symlink or group/world writable"
        );
    }
    if std::fs::read_dir(path)?.next().is_some() {
        bail!("mountpoint must be empty");
    }
    Ok(canonical)
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The SFTP server's process: the first of [`SFTP_SERVERS`] that exists, else
/// `sftp-server` on `PATH`, started in
/// `remote_path` (also its `-d` start directory), with `-R` when read-only.
pub fn sftp_server(remote_path: &str, read_only: bool) -> pb::ProcessSpec {
    let flags = format!(
        "-d {}{}",
        quote(remote_path),
        if read_only { " -R" } else { "" }
    );
    let mut script = String::new();
    for server in SFTP_SERVERS {
        script.push_str(&format!(
            "if [ -x {server} ]; then exec {server} {flags}; fi; "
        ));
    }
    script.push_str(&format!(
        "if server=$(command -v sftp-server); then exec \"$server\" {flags}; fi; \
         echo 'no SFTP server in the image (looked for {} and sftp-server on PATH)' >&2; exit 127",
        SFTP_SERVERS.join(", ")
    ));
    pb::ProcessSpec {
        shell: script,
        working_directory: remote_path.to_string(),
        ..Default::default()
    }
}

/// Bridge a started [`sshfs_command`] to an SFTP server inside the sandbox
/// until either ends: sshfs exiting (unmounted) ends the server's stdin; the
/// server ending (or the sandbox going away) ends sshfs's. Diagnostics from
/// both go to `diagnostics`. Fails when sshfs fails or the server cannot be
/// started; the mount is then gone or, if sshfs was killed, stale — see
/// [`unmount`].
pub async fn run(
    guest: &GuestServiceClient<Transport>,
    mut child: tokio::process::Child,
    remote_path: &str,
    read_only: bool,
    diagnostics: &mut (dyn AsyncWrite + Send + Unpin),
) -> Result<()> {
    let mut sshfs_in = child.stdin.take().context("sshfs stdin is not piped")?;
    let mut sshfs_out = child.stdout.take().context("sshfs stdout is not piped")?;
    let mut sshfs_err = child.stderr.take();

    let started = async {
        let mut call = guest.exec().await?;
        call.send(pb::ExecRequest {
            input: Some(Input::Start(Box::new(sftp_server(remote_path, read_only)))),
            ..Default::default()
        })
        .await?;
        Ok::<_, anyhow::Error>(call.into_split())
    }
    .await;
    let (mut tx, mut rx) = match started {
        Ok(halves) => halves,
        Err(error) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(error);
        }
    };

    let (diag_tx, mut diag_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let up = async {
        let mut buffer = vec![0u8; CHUNK];
        loop {
            let n = sshfs_out.read(&mut buffer).await.unwrap_or(0);
            if n == 0 {
                tx.close_send();
                return;
            }
            let message = pb::ExecRequest {
                input: Some(Input::Stdin(buffer[..n].to_vec())),
                ..Default::default()
            };
            if tx.send(message).await.is_err() {
                return;
            }
        }
    };
    let down = {
        let diag_tx = diag_tx.clone();
        async move {
            let result = async {
                while let Some(message) = rx.message().await? {
                    let response: pb::ExecResponse = message.to_owned_message();
                    match response.event.into_option().and_then(|e| e.event) {
                        Some(Event::Stdout(data)) => {
                            if sshfs_in.write_all(&data).await.is_err() {
                                break;
                            }
                        }
                        Some(Event::Stderr(data)) => {
                            let _ = diag_tx.send(data);
                        }
                        Some(Event::Exited(exited)) => return Ok(Some(*exited)),
                        _ => {}
                    }
                }
                Ok::<_, anyhow::Error>(None)
            }
            .await;
            // sshfs sees the session end.
            drop(sshfs_in);
            result
        }
    };
    let errors = async move {
        if let Some(stderr) = sshfs_err.as_mut() {
            let mut buffer = vec![0u8; 4096];
            while let Ok(n) = stderr.read(&mut buffer).await {
                if n == 0 {
                    break;
                }
                let _ = diag_tx.send(buffer[..n].to_vec());
            }
        }
    };
    let pass_on = async {
        while let Some(data) = diag_rx.recv().await {
            let _ = diagnostics.write_all(&data).await;
            let _ = diagnostics.flush().await;
        }
    };
    let ((), server, (), ()) = tokio::join!(up, down, errors, pass_on);
    let status = child.wait().await.context("wait for sshfs")?;
    let server = server?;
    if !status.success() {
        bail!("sshfs exited with {status}");
    }
    if let Some(exited) = server
        && exited.exit_code != 0
        && exited.signal == 0
    {
        bail!("the SFTP server exited with code {}", exited.exit_code);
    }
    Ok(())
}

/// Unmount a FUSE mount: `fusermount3 -u`, else `fusermount -u`.
pub async fn unmount(mountpoint: &Path) -> Result<()> {
    let mut last = None;
    for program in ["fusermount3", "fusermount"] {
        match tokio::process::Command::new(program)
            .arg("-u")
            .arg(mountpoint)
            .stdin(std::process::Stdio::null())
            .output()
            .await
        {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => {
                bail!(
                    "{program} -u {}: {}",
                    mountpoint.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                )
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => last = Some(program),
            Err(error) => return Err(error).with_context(|| format!("run {program}")),
        }
    }
    bail!(
        "neither fusermount3 nor fusermount is installed (last tried {})",
        last.unwrap_or("fusermount")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_handles_escaped_paths_and_stack_order() {
        // Two filesystems stacked at one path: the later line is on top.
        let text = "1 0 0:1 / /tmp/a\\040b rw - fuse.sshfs bruh-compute-one rw\n2 0 0:2 / /tmp/a\\040b rw - tmpfs replacement rw\n3 0 0:3 / /tmp/end\\040 rw - tmpfs trail\\04 rw\n";
        let info = parse_mountinfo(text, Path::new("/tmp/a b")).unwrap();
        assert_eq!(info.id, 2);
        assert_eq!(info.kind, "tmpfs");
        assert_eq!(info.source, "replacement");
        let end = parse_mountinfo(text, Path::new("/tmp/end ")).unwrap();
        assert_eq!(end.id, 3);
        assert_eq!(end.source, "trail\\04");
        assert!(parse_mountinfo(text, Path::new("/tmp/no")).is_none());
    }
}
