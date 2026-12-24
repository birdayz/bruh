//! Waiting on the terminal with `select(2)`: macOS's `poll(2)` does not
//! support devices and answers `POLLNVAL` for `/dev/tty`.

use std::os::fd::RawFd;
use std::time::Duration;

use super::{Tty, Woke};

/// Block until `wake` or `tty` is readable, or `timeout` passes (`None`:
/// forever). An interrupted wait is `ErrorKind::Interrupted`.
pub(crate) fn wait(
    wake: Option<RawFd>,
    tty: Option<RawFd>,
    timeout: Option<Duration>,
) -> std::io::Result<Woke> {
    let fds = [wake, tty];
    if fds
        .iter()
        .flatten()
        .any(|&fd| fd < 0 || fd >= libc::FD_SETSIZE as RawFd)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "descriptor outside select's range",
        ));
    }
    // SAFETY: an fd_set is plain data; FD_ZERO initialises it, and every fd
    // set below is within FD_SETSIZE.
    let mut read: libc::fd_set = unsafe { std::mem::zeroed() };
    unsafe { libc::FD_ZERO(&mut read) };
    let mut highest = -1;
    for &fd in fds.iter().flatten() {
        unsafe { libc::FD_SET(fd, &mut read) };
        highest = highest.max(fd);
    }
    let mut limit = timeout.map(|t| libc::timeval {
        tv_sec: t.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
        tv_usec: t.subsec_micros() as libc::suseconds_t,
    });
    let limit_ptr = limit
        .as_mut()
        .map_or(std::ptr::null_mut(), |t| t as *mut libc::timeval);
    // SAFETY: `read` holds only descriptors below `highest + 1`; the other
    // sets are null and the timeout is null or a valid timeval.
    let n = unsafe {
        libc::select(
            highest + 1,
            &mut read,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            limit_ptr,
        )
    };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `read` was filled by select for descriptors within range.
    let is_set = |fd: Option<RawFd>| fd.is_some_and(|fd| unsafe { libc::FD_ISSET(fd, &read) });
    let tty = match tty {
        Some(fd) if is_set(Some(fd)) => {
            // select has no hangup bit: a readable terminal with nothing to
            // read is at end of file, and one that refuses the question has
            // been revoked.
            let mut waiting: libc::c_int = 0;
            // SAFETY: FIONREAD writes one c_int.
            if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut waiting) } != 0 {
                Tty::Closed
            } else if waiting > 0 {
                Tty::Readable
            } else {
                Tty::HungUp
            }
        }
        _ => Tty::Quiet,
    };
    Ok(Woke {
        wake: is_set(wake),
        tty,
    })
}
