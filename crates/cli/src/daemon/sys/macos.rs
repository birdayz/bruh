//! The daemon socket's owner, by device, inode and change time: macOS has no
//! `O_PATH` to pin the inode with.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SocketOwner {
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

#[cfg(test)]
impl SocketOwner {
    pub(crate) fn id(&self) -> (u64, u64, i64, i64) {
        (self.dev, self.ino, self.ctime, self.ctime_nsec)
    }
}

pub(crate) fn socket_identity(path: &std::path::Path) -> Option<SocketOwner> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_socket() {
        return None;
    }
    Some(SocketOwner {
        dev: meta.dev(),
        ino: meta.ino(),
        ctime: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
    })
}

pub(crate) fn remove_owned_socket(path: &std::path::Path, owner: Option<SocketOwner>) {
    if let Some(owner) = owner
        && socket_identity(path) == Some(owner)
    {
        let _ = std::fs::remove_file(path);
    }
}
