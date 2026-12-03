//! Private Unix listeners and their inode-scoped cleanup.
use anyhow::{Context, Result, bail};
use std::{
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tokio::net::{UnixListener, UnixStream};

pub(super) struct Listener {
    pub(super) listener: UnixListener,
    path: PathBuf,
    device: u64,
    inode: u64,
}
impl Listener {
    pub(super) async fn bind(path: &Path) -> Result<Self> {
        let parent = path.parent().context("socket needs a parent directory")?;
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let listener = match UnixListener::bind(path) {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                let previous = std::fs::symlink_metadata(path)?;
                if !previous.file_type().is_socket() {
                    bail!("refusing to replace non-socket {}", path.display());
                }
                // Only ECONNREFUSED proves a stale Unix listener. Permission
                // failures, a full backlog, and timeouts must fail closed.
                match tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    UnixStream::connect(path),
                )
                .await
                {
                    Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
                    _ => bail!(
                        "sandbox socket is already live or inaccessible: {}",
                        path.display()
                    ),
                }
                let current = std::fs::symlink_metadata(path)?;
                if current.dev() != previous.dev() || current.ino() != previous.ino() {
                    bail!("sandbox socket changed during startup: {}", path.display());
                }
                std::fs::remove_file(path)?;
                UnixListener::bind(path)?
            }
            Err(error) => return Err(error.into()),
        };
        let metadata = std::fs::symlink_metadata(path)?;
        let owned = Self {
            listener,
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(owned)
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path)
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn live_peers_and_non_sockets_are_never_unlinked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control");
        let first = Listener::bind(&path).await.unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        assert!(Listener::bind(&path).await.is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(first);
        assert!(!path.exists());
        std::fs::write(&path, "not a socket").unwrap();
        assert!(Listener::bind(&path).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a socket");
    }

    #[tokio::test]
    async fn stale_listener_is_replaced_but_drop_keeps_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let listener = Listener::bind(&path).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        let replacement = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        drop(listener);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        drop(replacement);
    }
}
