//! The readiness pipe: one byte only once the guest socket listens, EOF otherwise.
//! The daemon binary runs only in a Linux guest (docs/specs/platforms.md).
#![cfg(target_os = "linux")]
use std::{
    fs::File,
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
};

fn pipe() -> (File, OwnedFd) {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

/// Spawns the daemon with `fd` installed as descriptor 3, then drops the
/// test's copy so the child holds the only one.
fn spawn(args: &[&str], fd: OwnedFd) -> Child {
    let raw = fd.as_raw_fd();
    let mut command = Command::new(env!("CARGO_BIN_EXE_bruh-sandbox-guestd"));
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(raw, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    drop(fd);
    child
}

fn read_all(mut reader: File) -> Vec<u8> {
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    bytes
}

#[test]
fn serve_signals_once_after_the_socket_listens() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("guest.sock");
    let (mut reader, writer) = pipe();
    let mut child = spawn(
        &["serve", "--ready-fd", "3", socket.to_str().unwrap()],
        writer,
    );
    let mut byte = [0; 1];
    assert_eq!(reader.read(&mut byte).unwrap(), 1);
    assert_eq!(&byte, b"R");
    assert!(socket.exists());
    // The daemon closed its end after the byte: nothing more, then EOF.
    assert!(read_all(reader).is_empty());
    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn failure_before_listening_is_eof_without_a_byte() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("guest.sock");
    // The guest socket cannot bind: no byte.
    std::fs::write(&missing, b"not a socket").unwrap();
    let (reader, writer) = pipe();
    let mut child = spawn(
        &["serve", "--ready-fd", "3", missing.to_str().unwrap()],
        writer,
    );
    assert!(read_all(reader).is_empty());
    assert!(!child.wait().unwrap().success());
    // init outside PID 1 refuses, and its copy is closed on the way out.
    let (reader, writer) = pipe();
    let mut child = spawn(
        &["init", "--ready-fd", "3", missing.to_str().unwrap()],
        writer,
    );
    assert!(read_all(reader).is_empty());
    assert!(!child.wait().unwrap().success());
}

#[test]
fn readiness_descriptor_must_be_an_open_write_only_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("guest.sock");
    let file = dir.path().join("file");
    std::fs::write(&file, b"").unwrap();
    let regular = OwnedFd::from(std::fs::OpenOptions::new().write(true).open(&file).unwrap());
    let (reader, _writer) = pipe();
    for (fd, flag) in [(regular, "3"), (OwnedFd::from(reader), "3")] {
        let mut child = spawn(&["serve", "--ready-fd", flag, socket.to_str().unwrap()], fd);
        assert!(!child.wait().unwrap().success());
    }
    for flag in ["2", "-1", "x", "99"] {
        let (_reader, writer) = pipe();
        let mut child = spawn(
            &["serve", "--ready-fd", flag, socket.to_str().unwrap()],
            writer,
        );
        assert!(!child.wait().unwrap().success(), "{flag}");
    }
    assert!(!Path::new(&socket).exists());
    assert_eq!(std::fs::read(&file).unwrap(), b"");
}
