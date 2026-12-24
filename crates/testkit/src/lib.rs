//! Helpers shared by tests across the workspace.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Write an executable file (a fake `gh`, `ssh`, `docker`, ...) that a test
/// is about to run, without ever holding it open for writing in this process.
///
/// `execve` fails with `ETXTBSY` ("text file busy") while *any* process holds
/// the file open for writing. Tests run on many threads, and a thread that
/// spawns a child forks this process's whole descriptor table: if that happens
/// while another test has its script open for writing, the child keeps a write
/// handle until it execs. `O_CLOEXEC` only shortens that window, and renaming
/// the finished file does not help, since the open handle is to the same inode.
/// So the file is written by a short-lived `sh` instead: its write descriptor
/// exists only in that process, which has exited before this returns, and no
/// fork in this process can ever inherit it.
///
/// Replaces `path` if it exists; `mode` is applied with `chmod`.
pub fn write_executable(path: impl AsRef<Path>, contents: impl AsRef<[u8]>, mode: u32) {
    let path = path.as_ref();
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod "$2" "$1""#, "sh"])
        .arg(path)
        .arg(format!("{mode:o}"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn sh to write {}: {e}", path.display()));
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(contents.as_ref())
        .unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    let status = child.wait().expect("wait for sh");
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
}

/// A socket file nobody listens on, as a crashed daemon leaves one.
///
/// Bound in a forked child that exits at once, never in this process: a
/// listener bound and dropped here is still listening while any child
/// another test thread forked meanwhile holds its descriptor (until that
/// child execs, close-on-exec or not), and a connect then succeeds. With
/// eight threads spawning, about one dropped listener in five still
/// accepted a connection, and the test read its stale socket as live.
pub fn stale_unix_socket(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    assert!(bytes.len() < address.sun_path.len());
    for (to, from) in address.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    let length = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: the child only calls the async-signal-safe socket, bind,
    // listen and _exit on memory prepared before the fork.
    unsafe {
        let child = libc::fork();
        assert!(child >= 0, "fork: {}", std::io::Error::last_os_error());
        if child == 0 {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            let bound = fd >= 0
                && libc::bind(fd, (&raw const address).cast(), length) == 0
                && libc::listen(fd, 1) == 0;
            libc::_exit(if bound { 0 } else { 1 });
        }
        let mut status = 0;
        assert_eq!(libc::waitpid(child, &mut status, 0), child);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "binding {} in the child failed",
            path.display()
        );
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn writes_runs_and_replaces() {
        let dir = std::env::temp_dir().join(format!("bruh-testkit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fake tool");
        write_executable(&path, "#!/bin/sh\necho one\n", 0o700);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let out = Command::new(&path).output().unwrap();
        assert_eq!(out.stdout, b"one\n");
        write_executable(&path, "#!/bin/sh\necho two\n", 0o755);
        assert_eq!(Command::new(&path).output().unwrap().stdout, b"two\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The race this exists for: threads spawning children nonstop while
    /// fresh scripts are written and run. With `std::fs::write` instead, a
    /// few percent of these runs fail with ETXTBSY.
    #[test]
    fn runs_never_fail_with_etxtbsy_while_other_threads_spawn() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!("bruh-testkit-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let spawners: Vec<_> = (0..4)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = Command::new("true").status();
                    }
                })
            })
            .collect();
        let mut failed = Vec::new();
        for i in 0..200 {
            let path = dir.join(format!("fake-{i}"));
            write_executable(&path, "#!/bin/sh\nexit 0\n", 0o755);
            if let Err(e) = Command::new(&path).status() {
                failed.push(e);
            }
        }
        stop.store(true, Ordering::Relaxed);
        for spawner in spawners {
            spawner.join().unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(failed.is_empty(), "{failed:?}");
    }

    /// The other half of the same race: a listener bound here and dropped
    /// can still accept while threads spawn. One bound by `stale_unix_socket`
    /// never does.
    #[test]
    fn a_stale_socket_refuses_while_other_threads_spawn() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!("bruh-testkit-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let spawners: Vec<_> = (0..4)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = Command::new("true").status();
                    }
                })
            })
            .collect();
        let mut accepted = 0;
        for i in 0..300 {
            let path = dir.join(format!("s{i}"));
            stale_unix_socket(&path);
            if !matches!(std::os::unix::net::UnixStream::connect(&path),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused)
            {
                accepted += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        for spawner in spawners {
            spawner.join().unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(accepted, 0);
    }
}
