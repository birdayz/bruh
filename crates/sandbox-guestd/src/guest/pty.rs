//! Pseudo-terminals for `Exec` with `terminal`. The child gets the slave as
//! its controlling terminal in a new session; the daemon keeps the master,
//! non-blocking, for output, stdin and resizes.
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};
use tokio::io::{Interest, unix::AsyncFd};

pub(super) struct Pty {
    pub(super) master: OwnedFd,
    pub(super) slave: OwnedFd,
}

/// Both ends are close-on-exec from the moment they exist: a process spawned
/// concurrently by another call must never inherit this terminal (its slave
/// would keep our output open past our process's exit).
pub(super) fn open(rows: u32, columns: u32) -> io::Result<Pty> {
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if master < 0 {
        return Err(io::Error::last_os_error());
    }
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    let fd = master.as_raw_fd();
    if unsafe { libc::grantpt(fd) } != 0 || unsafe { libc::unlockpt(fd) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut name = [0 as libc::c_char; 128];
    #[cfg(not(target_os = "macos"))]
    {
        let error = unsafe { libc::ptsname_r(fd, name.as_mut_ptr(), name.len()) };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
    }
    // macOS has no ptsname_r in libc; TIOCPTYGNAME fills the same 128 bytes.
    #[cfg(target_os = "macos")]
    if unsafe { libc::ioctl(fd, libc::TIOCPTYGNAME as _, name.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let slave = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave < 0 {
        return Err(io::Error::last_os_error());
    }
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    let size = winsize(rows, columns);
    if unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ as _, &size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Pty { master, slave })
}

fn winsize(rows: u32, columns: u32) -> libc::winsize {
    libc::winsize {
        ws_row: rows.min(u16::MAX as u32) as u16,
        ws_col: columns.min(u16::MAX as u32) as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// Runs in the forked child before exec: a new session whose controlling
/// terminal is the slave, already installed as stdin.
pub(super) fn make_controlling() -> io::Result<()> {
    if unsafe { libc::setsid() } < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::ioctl(0, libc::TIOCSCTTY as _, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) struct Master(AsyncFd<OwnedFd>);

impl Master {
    pub(super) fn new(fd: OwnedFd) -> io::Result<Self> {
        AsyncFd::with_interest(fd, Interest::READABLE | Interest::WRITABLE).map(Self)
    }

    pub(super) fn resize(&self, rows: u32, columns: u32) {
        let size = winsize(rows, columns);
        unsafe {
            libc::ioctl(self.0.as_raw_fd(), libc::TIOCSWINSZ as _, &size);
        }
    }

    /// The terminal's foreground process group, if any.
    pub(super) fn foreground(&self) -> Option<u32> {
        let group = unsafe { libc::tcgetpgrp(self.0.as_raw_fd()) };
        (group > 1).then_some(group as u32)
    }

    /// The terminal's end-of-file character, for a half-closed request stream.
    pub(super) fn eof_char(&self) -> u8 {
        let mut termios: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(self.0.as_raw_fd(), &mut termios) } == 0 {
            termios.c_cc[libc::VEOF]
        } else {
            4
        }
    }

    /// Reads output; `Ok(0)` once every slave descriptor is closed (EIO).
    pub(super) async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.0.readable().await?;
            match guard.try_io(|fd| {
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(Err(error)) if error.raw_os_error() == Some(libc::EIO) => return Ok(0),
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }

    pub(super) async fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let mut guard = self.0.writable().await?;
            match guard.try_io(|fd| {
                let n = unsafe { libc::write(fd.as_raw_fd(), data.as_ptr().cast(), data.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(Ok(n)) => data = &data[n..],
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(Err(error)) => return Err(error),
                Err(_would_block) => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The final state only; that no concurrent spawn inherits either end
    /// before it is set is `concurrently_spawned_processes_never_inherit_a_terminal`
    /// in `tests/guest.rs`.
    #[test]
    fn both_ends_are_close_on_exec_and_sized() {
        let pty = open(24, 80).unwrap();
        for fd in [pty.master.as_raw_fd(), pty.slave.as_raw_fd()] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(flags & libc::FD_CLOEXEC != 0);
        }
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::ioctl(pty.slave.as_raw_fd(), libc::TIOCGWINSZ as _, &mut size) },
            0
        );
        assert_eq!((size.ws_row, size.ws_col), (24, 80));
    }
}
