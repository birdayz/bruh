//! How the `bash` tool hands a script to its shell: on an inherited descriptor,
//! so that the command is in no argument list for `pgrep -f` to match, and
//! through no file, so that a missing, read-only or full temporary directory
//! does not stop commands from running. The script ends in a NUL byte, so that
//! its reader can tell the whole of it from a part.
//!
//! Linux uses a `memfd`, which holds all of the script before the shell starts.
//! Where there is none (macOS, or a kernel or sandbox refusing it) a pipe does,
//! filled as far as it takes before the shell starts and by a thread after.

use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::Stdio;

/// `script` as the bytes its shell reads.
pub(super) fn source_bytes(script: &str) -> io::Result<Vec<u8>> {
    if script.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "script contains a NUL byte",
        ));
    }
    Ok([script.as_bytes(), b"\0"].concat())
}

/// A readable descriptor delivering `script`, for a child's stdin.
pub(super) fn script_source(script: &str) -> io::Result<Stdio> {
    let bytes = source_bytes(script)?;
    Ok(match platform::memory_file(&bytes) {
        Ok(file) => file.into(),
        Err(_) => pipe(bytes)?.into(),
    })
}

fn pipe(bytes: Vec<u8>) -> io::Result<OwnedFd> {
    let (reader, mut writer) = io::pipe()?;
    // What fits now needs no thread, and arrives even if bruh exits next.
    set_nonblocking(&writer, true)?;
    let mut written = 0;
    while written < bytes.len() {
        match writer.write(&bytes[written..]) {
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => return Err(e),
        }
    }
    if written < bytes.len() {
        set_nonblocking(&writer, false)?;
        std::thread::Builder::new()
            .name("bruh-bash-source".into())
            // A shell that exits without reading it all breaks the pipe.
            .spawn(move || writer.write_all(&bytes[written..]))?;
    }
    Ok(reader.into())
}

fn set_nonblocking(fd: &impl AsRawFd, nonblocking: bool) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    // SAFETY: fcntl on a descriptor borrowed for the call, without pointers.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    let flags = if nonblocking {
        flags | libc::O_NONBLOCK
    } else {
        flags & !libc::O_NONBLOCK
    };
    // SAFETY: as above.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs::File;
    use std::io::{self, Seek, Write};
    use std::os::fd::FromRawFd;

    /// An anonymous file in memory holding `bytes`, at its start.
    pub(super) fn memory_file(bytes: &[u8]) -> io::Result<File> {
        // SAFETY: the name is a NUL-terminated literal.
        let fd = unsafe { libc::memfd_create(c"bruh-script".as_ptr(), libc::MFD_CLOEXEC) };
        if fd == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor that nothing else owns.
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(bytes)?;
        file.rewind()?;
        Ok(file)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::fs::File;
    use std::io;

    /// macOS has no `memfd`: the script goes through a pipe.
    pub(super) fn memory_file(_: &[u8]) -> io::Result<File> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// More than any pipe holds, so the writing thread has to finish it.
    #[test]
    fn a_pipe_delivers_a_script_larger_than_its_buffer() {
        let bytes = source_bytes(&"x".repeat(3 << 20)).unwrap();
        let mut read = Vec::new();
        std::fs::File::from(pipe(bytes.clone()).unwrap())
            .read_to_end(&mut read)
            .unwrap();
        assert_eq!(read, bytes);
    }
}
