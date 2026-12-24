//! The daemon socket's owner, pinned by an `O_PATH` descriptor.

#[derive(Debug)]
pub(crate) struct SocketOwner(pub(crate) std::fs::File);

impl SocketOwner {
    pub(crate) fn id(&self) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = self.0.metadata().ok()?;
        Some((meta.dev(), meta.ino()))
    }
}

pub(crate) fn socket_identity(path: &std::path::Path) -> Option<SocketOwner> {
    use std::ffi::CString;
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::FileTypeExt as _;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // Pin the socket inode with O_PATH while draining so the kernel cannot
    // free and recycle its inode number to a replacement daemon (e.g. on ext4).
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    let pinned = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let meta = pinned.metadata().ok()?;
    if !meta.file_type().is_socket() {
        return None;
    }
    Some(SocketOwner(pinned))
}

pub(crate) fn remove_owned_socket(path: &std::path::Path, owner: Option<SocketOwner>) {
    use std::os::unix::fs::MetadataExt as _;
    if let Some(owner) = owner
        && let Some(owner_id) = owner.id()
        && let Ok(meta) = std::fs::symlink_metadata(path)
        && (meta.dev(), meta.ino()) == owner_id
    {
        let _ = std::fs::remove_file(path);
    }
}
