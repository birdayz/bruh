//! One-shot readiness notification to the host. The host passes the write end
//! of a pipe it holds (runsc `--pass-fd`) to `init --ready-fd N`; init hands it
//! to `serve` alone, which writes one byte only after its private socket is
//! listening and then closes it. Any exit before that leaves the host with EOF.
use anyhow::{Context, Result, bail, ensure};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub(super) const FLAG: &str = "--ready-fd";

/// Claims an inherited descriptor, which must be a pipe/FIFO opened for
/// writing. It is made close-on-exec at once so nothing else inherits it.
pub(super) fn claim(fd: &str) -> Result<OwnedFd> {
    let fd: RawFd = fd.parse().context("invalid readiness descriptor")?;
    ensure!(fd > 2, "readiness descriptor must not be stdio");
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    ensure!(
        flags >= 0,
        "readiness descriptor {fd} is not open: {}",
        std::io::Error::last_os_error()
    );
    // Owned from here on: closed on every error path below.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } != 0 {
        bail!(
            "seal readiness descriptor: {}",
            std::io::Error::last_os_error()
        );
    }
    let mut status: libc::stat = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { libc::fstat(fd, &mut status) } == 0,
        "stat readiness descriptor: {}",
        std::io::Error::last_os_error()
    );
    ensure!(
        status.st_mode & libc::S_IFMT == libc::S_IFIFO,
        "readiness descriptor must be a pipe"
    );
    let access = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    ensure!(
        access >= 0 && access & libc::O_ACCMODE == libc::O_WRONLY,
        "readiness descriptor must be write-only"
    );
    Ok(owned)
}

/// Writes the single readiness byte and closes the descriptor. A host that
/// already gave up (EPIPE) is not a daemon failure.
pub(super) fn signal(fd: OwnedFd) {
    loop {
        let written = unsafe { libc::write(fd.as_raw_fd(), b"R".as_ptr().cast(), 1) };
        if written >= 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            eprintln!("sandbox readiness notification: {error}");
            break;
        }
    }
}

/// For init: the descriptor stays close-on-exec in init itself and becomes
/// inheritable only inside the forked `serve` child, just before exec.
pub(super) fn inherit_in_child(fd: RawFd) -> std::io::Result<()> {
    if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
