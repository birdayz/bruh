use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::broadcast;

use crate::LoaderEvent;
use crate::file::{QUIET, poll_path};

/// Observe `path` through inotify on its parent until `stop` wakes us. There
/// is no timeout: an unchanged file costs no wakeups. A missing parent is
/// watched through its nearest existing ancestor. Only when inotify itself
/// fails does this fall back to comparing the file `every` so often.
pub(crate) fn watch_path(
    path: PathBuf,
    changes: broadcast::Sender<LoaderEvent>,
    stop: UnixStream,
    every: Duration,
) {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let degrade = |reason: String| {
        let _ = changes.send(LoaderEvent::Degraded(format!(
            "{reason}; checking every {}s",
            every.as_secs_f32()
        )));
    };
    let (Some(dir), Some(file)) = (path.parent(), path.file_name()) else {
        degrade("configuration path has no file name".into());
        return poll_path(path, changes, stop, every);
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    // Nonblocking, so a read after readiness can never wait.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        degrade(format!("could not watch configuration directory ({error})"));
        return poll_path(path, changes, stop, every);
    }
    let inotify = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut watch = match Watch::nearest(fd, dir) {
        Ok(watch) => watch,
        Err(error) => {
            drop(inotify);
            degrade(format!("could not watch configuration directory ({error})"));
            return poll_path(path, changes, stop, every);
        }
    };

    let mut buffer = [0_u8; 8192];
    let failed = loop {
        let mut fds = [fd, stop.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break Some(format!("configuration watcher failed ({error})"));
        }
        if fds[1].revents != 0 {
            break None;
        }
        if fds[0].revents & !libc::POLLIN != 0 {
            break Some("configuration watcher failed".into());
        }
        let read =
            unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len() as libc::size_t) };
        if read <= 0 {
            continue;
        }
        let mut relevant = false;
        let mut rewatch = false;
        let mut offset = 0;
        while offset + std::mem::size_of::<libc::inotify_event>() <= read as usize {
            let event = unsafe {
                std::ptr::read_unaligned(buffer.as_ptr().add(offset).cast::<libc::inotify_event>())
            };
            let base = offset + std::mem::size_of::<libc::inotify_event>();
            let end = (base + event.len as usize).min(read as usize);
            let nul = buffer[base..end]
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(end - base);
            let name = &buffer[base..base + nul];
            offset = end;
            if event.mask & libc::IN_Q_OVERFLOW != 0 {
                // Anything may have been missed, including a directory
                // appearing: look again from the top.
                rewatch = true;
                continue;
            }
            if event.wd != watch.wd {
                // Queued before we replaced that watch.
                continue;
            }
            if event.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                // Removed, unmounted, or following the directory elsewhere:
                // it no longer describes this path.
                rewatch = true;
            } else if watch.next.is_empty() {
                relevant |= name == file.as_bytes();
            } else {
                rewatch |= name == watch.next.as_slice();
            }
        }
        if rewatch {
            unsafe { libc::inotify_rm_watch(fd, watch.wd) };
            match Watch::nearest(fd, dir) {
                Ok(next) => watch = next,
                Err(error) => {
                    break Some(format!("could not watch configuration directory ({error})"));
                }
            }
            // The file may have come or gone with its directory.
            relevant = true;
        }
        if relevant {
            std::thread::sleep(QUIET);
            // The edge itself is authoritative even when metadata was restored
            // or content was replaced by equal bytes. The hub cheaply removes
            // equal complete values.
            let _ = changes.send(LoaderEvent::Invalidated);
        }
    };
    drop(inotify);
    if let Some(reason) = failed {
        degrade(reason);
        poll_path(path, changes, stop, every);
    }
}

/// One inotify watch on the configuration directory, or on its nearest
/// existing ancestor while it is missing.
struct Watch {
    wd: libc::c_int,
    /// The component under the watched ancestor that leads to the directory;
    /// empty when the directory itself is watched.
    next: Vec<u8>,
}

impl Watch {
    fn nearest(fd: libc::c_int, dir: &Path) -> std::io::Result<Self> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        // A directory can appear or vanish between looking and watching; a
        // few retries settle any real race, and a path that never settles is
        // an error rather than a spin.
        for _ in 0..64 {
            let mut at = dir;
            let mut next: &[u8] = &[];
            while !at.is_dir() {
                next = at.file_name().map(OsStrExt::as_bytes).unwrap_or_default();
                at = match at.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent,
                    Some(_) => Path::new("."),
                    None => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "no existing ancestor",
                        ));
                    }
                };
            }
            let mask = if next.is_empty() {
                libc::IN_CREATE
                    | libc::IN_DELETE
                    | libc::IN_MOVED_FROM
                    | libc::IN_MOVED_TO
                    | libc::IN_CLOSE_WRITE
                    | libc::IN_ATTRIB
                    | libc::IN_DELETE_SELF
                    | libc::IN_MOVE_SELF
            } else {
                libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF
            };
            let target = CString::new(at.as_os_str().as_bytes())
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
            let wd =
                unsafe { libc::inotify_add_watch(fd, target.as_ptr(), mask | libc::IN_ONLYDIR) };
            if wd < 0 {
                let error = std::io::Error::last_os_error();
                if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
                    continue;
                }
                return Err(error);
            }
            // Created after we looked, before the watch could report it.
            if !next.is_empty() && at.join(std::ffi::OsStr::from_bytes(next)).is_dir() {
                unsafe { libc::inotify_rm_watch(fd, wd) };
                continue;
            }
            return Ok(Watch {
                wd,
                next: next.to_vec(),
            });
        }
        Err(std::io::Error::other("the directory kept changing"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::tests::{invalidated, write};

    /// The next event matching `wanted`, skipping others, within five seconds.
    fn expect(
        events: &mut broadcast::Receiver<LoaderEvent>,
        wanted: impl Fn(&LoaderEvent) -> bool,
    ) -> LoaderEvent {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match events.try_recv() {
                Ok(event) if wanted(&event) => return event,
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        panic!("no matching loader event within five seconds");
    }

    /// Watch `path` with comparison effectively off, so that every
    /// invalidation observed came from inotify.
    fn inotify_only(
        path: &Path,
    ) -> (
        UnixStream,
        std::thread::JoinHandle<()>,
        broadcast::Receiver<LoaderEvent>,
    ) {
        let (changes, events) = broadcast::channel(256);
        let (stop, stopped) = UnixStream::pair().unwrap();
        let observed = path.to_path_buf();
        let observer = std::thread::spawn(move || {
            watch_path(observed, changes, stopped, Duration::from_secs(3600))
        });
        // Let the observer settle into its wait before the filesystem moves.
        std::thread::sleep(Duration::from_millis(100));
        (stop, observer, events)
    }

    fn no_degradation(events: &mut broadcast::Receiver<LoaderEvent>) {
        let seen: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(
            !seen.iter().any(|e| matches!(e, LoaderEvent::Degraded(_))),
            "{seen:?}"
        );
    }

    #[test]
    fn the_nearest_existing_ancestor_is_watched_for_the_next_component() {
        let root = tempfile::tempdir().unwrap();
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        assert!(fd >= 0);
        let missing = Watch::nearest(fd, &root.path().join("a/b/c")).unwrap();
        assert_eq!(missing.next, b"a");
        let present = Watch::nearest(fd, root.path()).unwrap();
        assert!(present.next.is_empty());
        unsafe { libc::close(fd) };
    }

    #[test]
    fn a_missing_directory_is_watched_until_it_and_the_file_appear() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a/b/config.yaml");
        let (stop, observer, mut events) = inotify_only(&path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write(&path, "one");
        expect(&mut events, invalidated);
        // Now the directory itself is watched: an edit is reported.
        std::thread::sleep(Duration::from_millis(100));
        while events.try_recv().is_ok() {}
        write(&path, "two");
        expect(&mut events, invalidated);
        no_degradation(&mut events);
        drop(stop);
        observer.join().unwrap();
    }

    #[test]
    fn a_directory_that_goes_away_is_watched_again_when_it_returns() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("bruh");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.yaml");
        write(&path, "one");
        let (stop, observer, mut events) = inotify_only(&path);
        std::fs::remove_dir_all(&dir).unwrap();
        expect(&mut events, invalidated);
        std::fs::create_dir(&dir).unwrap();
        write(&path, "back");
        expect(&mut events, invalidated);
        no_degradation(&mut events);
        drop(stop);
        observer.join().unwrap();
    }

    #[test]
    fn a_moved_directory_is_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("bruh");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.yaml");
        let (stop, observer, mut events) = inotify_only(&path);
        let moved = root.path().join("elsewhere");
        std::fs::rename(&dir, &moved).unwrap();
        expect(&mut events, invalidated);
        std::thread::sleep(Duration::from_millis(100));
        while events.try_recv().is_ok() {}
        write(&moved.join("config.yaml"), "not ours");
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            events.try_recv().is_err(),
            "a file under the old directory's new name was reported"
        );
        std::fs::create_dir(&dir).unwrap();
        write(&path, "ours");
        expect(&mut events, invalidated);
        no_degradation(&mut events);
        drop(stop);
        observer.join().unwrap();
    }
}
