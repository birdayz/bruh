//! `AF_VSOCK` listeners, for a guest inside a Firecracker microVM: hostd
//! reaches `serve` through Firecracker's vsock device instead of a bridge
//! process. Connections are handed out as Tokio `UnixStream`s, which only
//! `recv`, `write` and `shutdown` their descriptor, all of which a stream
//! vsock socket supports; their addresses are never asked for.
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use tokio::io::unix::AsyncFd;
use tokio::net::UnixStream;

/// A listening socket on `port` for any CID. `nonblocking` for Tokio.
pub fn bind(port: u32, nonblocking: bool) -> io::Result<OwnedFd> {
    let flags =
        libc::SOCK_STREAM | libc::SOCK_CLOEXEC | if nonblocking { libc::SOCK_NONBLOCK } else { 0 };
    let fd = unsafe { libc::socket(libc::AF_VSOCK, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut address: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    address.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    address.svm_cid = libc::VMADDR_CID_ANY;
    address.svm_port = port;
    let bound = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&address as *const libc::sockaddr_vm).cast(),
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    };
    if bound != 0 || unsafe { libc::listen(socket.as_raw_fd(), 128) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

/// One accepted connection and its peer CID, close-on-exec; blocking unless `nonblocking`.
pub fn accept_with_cid(listener: RawFd, nonblocking: bool) -> io::Result<(OwnedFd, u32)> {
    let flags = libc::SOCK_CLOEXEC | if nonblocking { libc::SOCK_NONBLOCK } else { 0 };
    loop {
        let mut address: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
        let mut length = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        let fd = unsafe {
            libc::accept4(
                listener,
                (&mut address as *mut libc::sockaddr_vm).cast(),
                &mut length,
                flags,
            )
        };
        if fd >= 0 {
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            if length as usize != std::mem::size_of::<libc::sockaddr_vm>()
                || address.svm_family != libc::AF_VSOCK as libc::sa_family_t
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected vsock peer address",
                ));
            }
            return Ok((fd, address.svm_cid));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// One accepted connection, close-on-exec; blocking unless `nonblocking`.
pub fn accept(listener: RawFd, nonblocking: bool) -> io::Result<OwnedFd> {
    accept_with_cid(listener, nonblocking).map(|(fd, _)| fd)
}

/// A blocking connection to `port` on `cid`.
pub fn connect(cid: u32, port: u32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut address: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    address.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    address.svm_cid = cid;
    address.svm_port = port;
    let connected = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            (&address as *const libc::sockaddr_vm).cast(),
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    };
    if connected != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

/// A Tokio listener for `serve`.
pub struct Listener {
    fd: AsyncFd<OwnedFd>,
}

impl Listener {
    /// Must be called within a Tokio runtime.
    pub fn bind(port: u32) -> io::Result<Self> {
        Ok(Self {
            fd: AsyncFd::new(bind(port, true)?)?,
        })
    }

    pub async fn accept(&self) -> io::Result<UnixStream> {
        loop {
            let mut guard = self.fd.readable().await?;
            match guard.try_io(|fd| accept(fd.as_raw_fd(), true)) {
                Ok(result) => {
                    let fd = result?;
                    let stream = std::os::unix::net::UnixStream::from(fd);
                    return UnixStream::from_std(stream);
                }
                Err(_would_block) => continue,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn accept_with_cid_rejects_non_vsock_peer_address() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unix.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        let error = accept_with_cid(listener.as_raw_fd(), false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    #[ignore = "requires vsock_loopback kernel support"]
    fn loopback_accept_with_cid_reports_local_cid() {
        let port = 39_123;
        let listener = bind(port, false).unwrap();
        let client_thread = std::thread::spawn(move || {
            let fd = connect(libc::VMADDR_CID_LOCAL, port).unwrap();
            let mut stream = std::os::unix::net::UnixStream::from(fd);
            stream.write_all(b"ping").unwrap();
        });
        let (fd, cid) = accept_with_cid(listener.as_raw_fd(), false).unwrap();
        assert_eq!(cid, libc::VMADDR_CID_LOCAL);
        let mut stream = std::os::unix::net::UnixStream::from(fd);
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        client_thread.join().unwrap();
    }
}
