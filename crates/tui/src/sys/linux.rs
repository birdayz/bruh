//! Waiting on the terminal with `poll(2)`.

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
    let mut fds = [
        libc::pollfd {
            fd: wake.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: tty.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let ms = timeout.map_or(-1, |t| i32::try_from(t.as_millis()).unwrap_or(i32::MAX));
    // SAFETY: two valid pollfd entries; a negative fd is ignored.
    let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let revents = fds[1].revents;
    let tty = if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        // Hung-up ttys can report POLLIN alongside POLLHUP|POLLERR and then
        // yield 0-byte reads.
        if revents & libc::POLLIN == 0 {
            Tty::Closed
        } else {
            Tty::HungUp
        }
    } else if revents & libc::POLLIN != 0 {
        Tty::Readable
    } else {
        Tty::Quiet
    };
    Ok(Woke {
        wake: fds[0].revents != 0,
        tty,
    })
}
