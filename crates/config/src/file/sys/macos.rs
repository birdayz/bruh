use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::broadcast;

use crate::LoaderEvent;
use crate::file::{QUIET, poll_path, signature};

/// Observe `path` through kqueue until `stop` wakes us. The directory reports
/// entries coming and going (an atomic rename, a deletion), the file reports
/// writes in place; either wakes a comparison of the file's signature. The
/// file is also compared `every` so often: always as a safety net, and as the
/// only signal while the directory is missing. Only when kqueue itself fails
/// does this fall back to comparing alone.
pub(crate) fn watch_path(
    path: PathBuf,
    changes: broadcast::Sender<LoaderEvent>,
    stop: UnixStream,
    every: Duration,
) {
    let degrade = |reason: String| {
        let _ = changes.send(LoaderEvent::Degraded(format!(
            "{reason}; checking every {}s",
            every.as_secs_f32()
        )));
    };
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        degrade(format!("could not watch configuration directory ({error})"));
        return poll_path(path, changes, stop, every);
    }
    let queue = unsafe { OwnedFd::from_raw_fd(fd) };
    let dir = match path.parent() {
        Some(dir) if dir.as_os_str().is_empty() => Path::new(".").to_path_buf(),
        Some(dir) => dir.to_path_buf(),
        None => Path::new(".").to_path_buf(),
    };
    let timeout = libc::timespec {
        tv_sec: every.as_secs() as libc::time_t,
        tv_nsec: every.subsec_nanos() as libc::c_long,
    };

    let mut last = signature(&path);
    let failed = loop {
        // Opened afresh each round: a renamed or replaced file is a new vnode,
        // and closing the old descriptors removes their registrations.
        let watched = [open_for_events(&dir), open_for_events(&path)];
        let mut wanted = vec![event(stop.as_raw_fd(), libc::EVFILT_READ, 0)];
        wanted.extend(watched.iter().flatten().map(|file| {
            event(
                file.as_raw_fd(),
                libc::EVFILT_VNODE,
                libc::NOTE_WRITE
                    | libc::NOTE_EXTEND
                    | libc::NOTE_ATTRIB
                    | libc::NOTE_DELETE
                    | libc::NOTE_RENAME
                    | libc::NOTE_REVOKE,
            )
        }));
        let mut ready = [event(0, 0, 0); 4];
        let count = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                wanted.as_ptr(),
                wanted.len() as libc::c_int,
                ready.as_mut_ptr(),
                ready.len() as libc::c_int,
                &timeout,
            )
        };
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break Some(format!("configuration watcher failed ({error})"));
        }
        let ready = &ready[..count as usize];
        if ready.iter().any(|event| {
            event.filter == libc::EVFILT_READ && event.ident == stop.as_raw_fd() as usize
        }) {
            break None;
        }
        if !ready.is_empty() {
            std::thread::sleep(QUIET);
        }
        drop(watched);
        let now = signature(&path);
        if now != last {
            last = now;
            let _ = changes.send(LoaderEvent::Invalidated);
        }
    };
    drop(queue);
    if let Some(reason) = failed {
        degrade(reason);
        poll_path(path, changes, stop, every);
    }
}

/// A descriptor that only reports events, so it does not keep a volume busy.
fn open_for_events(path: &Path) -> Option<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EVTONLY)
        .open(path)
        .ok()
}

fn event(fd: RawFd, filter: i16, fflags: u32) -> libc::kevent {
    libc::kevent {
        ident: fd as libc::uintptr_t,
        filter,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags,
        data: 0,
        udata: std::ptr::null_mut(),
    }
}
