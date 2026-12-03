//! File calls. All synchronous filesystem work runs in `spawn_blocking`
//! closures that own a clone of the call's [`Active`]: a cancelled call keeps
//! counting until the syscall it started has actually returned.
use super::{error, gate::Active};
use bruh_sandbox_api::pb::{self, __buffa::oneof::write_file_request::Part};
use connectrpc::{ConnectError, InboundStream};
use futures_util::StreamExt;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use tokio::sync::mpsc;

/// The largest `ReadFile` chunk.
pub const CHUNK: usize = 64 * 1024;
const DEFAULT_MODE: u32 = 0o644;
/// Symlinks followed before giving up, as the kernel's `MAXSYMLINKS`.
const MAX_LINKS: usize = 40;

/// Runs `work` on the blocking pool; the closure owns `active`.
pub(super) async fn blocking<T: Send + 'static>(
    active: &Active,
    work: impl FnOnce() -> Result<T, ConnectError> + Send + 'static,
) -> Result<T, ConnectError> {
    let active = active.clone();
    tokio::task::spawn_blocking(move || {
        let _active = active;
        work()
    })
    .await
    .map_err(|e| ConnectError::internal(format!("blocking file work failed: {e}")))?
}

pub(super) type Chunks = mpsc::Receiver<Result<pb::ReadFileResponse, ConnectError>>;

/// Opens the file before answering, so a missing file fails the call; the
/// chunks follow from a task that owns `active`.
pub(super) async fn read(
    path: PathBuf,
    offset: u64,
    length: u64,
    active: Active,
) -> Result<Chunks, ConnectError> {
    let file = blocking(&active, move || {
        let file = File::open(&path).map_err(|e| error(e, &format!("open {}", path.display())))?;
        let metadata = file
            .metadata()
            .map_err(|e| error(e, &format!("stat {}", path.display())))?;
        if metadata.is_dir() {
            return Err(ConnectError::failed_precondition(format!(
                "{} is a directory",
                path.display()
            )));
        }
        let mut file = file;
        if offset > 0 {
            file.seek(SeekFrom::Start(offset))
                .map_err(|e| error(e, "seek"))?;
        }
        Ok(file)
    })
    .await?;
    let (tx, rx) = mpsc::channel(4);
    tokio::spawn(async move {
        let mut file = Some(file);
        let mut remaining = if length == 0 { u64::MAX } else { length };
        while remaining > 0 {
            let want = remaining.min(CHUNK as u64) as usize;
            let mut owned = file.take().expect("file returned by the last chunk");
            let chunk = blocking(&active, move || {
                let mut data = vec![0; want];
                let mut used = 0;
                while used < want {
                    match owned.read(&mut data[used..]) {
                        Ok(0) => break,
                        Ok(n) => used += n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(error(e, "read")),
                    }
                }
                data.truncate(used);
                Ok((owned, data))
            })
            .await;
            let data = match chunk {
                Ok((owned, data)) => {
                    file = Some(owned);
                    data
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            };
            if data.is_empty() {
                return;
            }
            remaining -= data.len() as u64;
            let eof = data.len() < want;
            let response = pb::ReadFileResponse {
                data,
                ..Default::default()
            };
            if tx.send(Ok(response)).await.is_err() || eof {
                return;
            }
        }
    });
    Ok(rx)
}

/// A temporary file next to the target; removed unless committed.
struct Temporary {
    path: PathBuf,
    committed: bool,
}
impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Follows symlinks in the final component, as `open(2)` does: a write to a
/// link writes its target, and a dangling link creates its target. Relative
/// link targets are relative to the link's directory.
fn resolve(path: &Path) -> Result<PathBuf, ConnectError> {
    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = std::fs::read_link(&current)
                    .map_err(|e| error(e, &format!("read link {}", current.display())))?;
                current = match current.parent() {
                    Some(parent) if target.is_relative() => parent.join(target),
                    _ => target,
                };
            }
            _ => return Ok(current),
        }
    }
    Err(ConnectError::failed_precondition(format!(
        "{}: too many levels of symbolic links",
        path.display()
    )))
}

/// A hidden temporary file in `target`'s directory, so the rename is atomic.
/// Its name does not embed the target's: a long valid name stays valid.
fn temporary(target: &Path, mode: u32) -> std::io::Result<(File, Temporary)> {
    let directory = target.parent().unwrap_or(Path::new("/"));
    loop {
        let path = directory.join(format!(
            ".bruh-write-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                let temporary = Temporary {
                    path,
                    committed: false,
                };
                // Exactly these bits, whatever the umask.
                file.set_permissions(std::fs::Permissions::from_mode(mode))?;
                return Ok((file, temporary));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// An unnamed file in the temporary directory, for data that cannot be staged
/// next to its target.
fn staging() -> std::io::Result<File> {
    let directory = std::env::temp_dir();
    loop {
        let path = directory.join(format!(
            ".bruh-write-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                std::fs::remove_file(&path)?;
                return Ok(file);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// How the received data reaches the target once the stream completes.
enum Commit {
    /// Appended to the target as it arrived.
    Appended,
    /// A temporary file next to the target, renamed over it.
    Rename(Temporary),
    /// The target itself, whose contents the staged data replaces.
    Overwrite(File),
}

/// Opens what the data is written to while the stream lasts.
fn open_for_write(header: pb::WriteFileHeader) -> Result<(PathBuf, File, Commit), ConnectError> {
    let requested = super::absolute(&header.path)?;
    if requested.file_name().is_none() {
        return Err(ConnectError::invalid_argument("the path names no file"));
    }
    if header.mode & !0o7777 != 0 {
        return Err(ConnectError::invalid_argument(
            "mode may only carry permission bits",
        ));
    }
    let path = resolve(&requested)?;
    if header.create_parents
        && let Some(parent) = path.parent()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| error(e, &format!("create {}", parent.display())))?;
    }
    if header.append {
        let mode = if header.mode == 0 {
            DEFAULT_MODE
        } else {
            header.mode
        };
        let created = OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        let file = match created {
            Ok(file) => {
                file.set_permissions(std::fs::Permissions::from_mode(mode))
                    .map_err(|e| error(e, "set the file mode"))?;
                file
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => OpenOptions::new()
                .append(true)
                .open(&path)
                .map_err(|e| error(e, &format!("open {}", path.display())))?,
            Err(e) => return Err(error(e, &format!("create {}", path.display()))),
        };
        return Ok((path, file, Commit::Appended));
    }
    let mode = match header.mode {
        0 => match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {
                return Err(ConnectError::failed_precondition(format!(
                    "{} is a directory",
                    path.display()
                )));
            }
            Ok(metadata) => metadata.permissions().mode() & 0o7777,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => DEFAULT_MODE,
            Err(e) => return Err(error(e, &format!("stat {}", path.display()))),
        },
        mode => mode,
    };
    let temporary_error = |e| {
        error(
            e,
            &format!(
                "create a temporary file in {}",
                path.parent().unwrap_or(Path::new("/")).display()
            ),
        )
    };
    match temporary(&path, mode) {
        Ok((file, temporary)) => Ok((path, file, Commit::Rename(temporary))),
        // An existing writable file in a directory we may not write to: its
        // contents are replaced in place once the stream completes, so a
        // cancelled write still leaves it unchanged. Not atomic.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let target = match OpenOptions::new().write(true).open(&path) {
                Ok(target) => target,
                // A new file needs the directory: that is what is denied.
                Err(open) if open.kind() == std::io::ErrorKind::NotFound => {
                    return Err(temporary_error(e));
                }
                Err(open) => return Err(error(open, &format!("open {}", path.display()))),
            };
            let staged = staging().map_err(|e| {
                error(
                    e,
                    &format!("stage the data in {}", std::env::temp_dir().display()),
                )
            })?;
            Ok((path, staged, Commit::Overwrite(target)))
        }
        Err(e) => Err(temporary_error(e)),
    }
}

/// Receives the data, then replaces the file. The temporary file is removed
/// when the call fails or is cancelled at any point before the rename; an
/// overwritten target is not touched before the stream completes.
pub(super) async fn write(
    mut requests: InboundStream<pb::WriteFileRequest>,
    active: Active,
) -> Result<u64, ConnectError> {
    let header = match requests.next().await {
        Some(Ok(request)) => match request.to_owned_message().part {
            Some(Part::Header(header)) => *header,
            _ => {
                return Err(ConnectError::invalid_argument(
                    "the first WriteFile request must carry the header",
                ));
            }
        },
        Some(Err(e)) => return Err(e),
        None => return Err(ConnectError::invalid_argument("WriteFile without a header")),
    };
    // `commit` is dropped with this future on cancellation, unlinking the
    // temporary file.
    let (path, file, commit) = blocking(&active, move || open_for_write(header)).await?;
    let mut file = Some(file);
    let mut written = 0u64;
    while let Some(request) = requests.next().await {
        let data = match request?.to_owned_message().part {
            Some(Part::Data(data)) => data,
            Some(Part::Header(_)) => {
                return Err(ConnectError::invalid_argument(
                    "only the first WriteFile request may carry the header",
                ));
            }
            None => continue,
        };
        if data.is_empty() {
            continue;
        }
        written += data.len() as u64;
        let mut owned = file.take().expect("file returned by the last write");
        file = Some(
            blocking(&active, move || {
                owned.write_all(&data).map_err(|e| error(e, "write"))?;
                Ok(owned)
            })
            .await?,
        );
    }
    let file = file.take().expect("file returned by the last write");
    blocking(&active, move || {
        let mut temporary = match commit {
            Commit::Appended => return file.sync_all().map_err(|e| error(e, "sync")),
            Commit::Overwrite(target) => return overwrite(file, target, &path),
            Commit::Rename(temporary) => temporary,
        };
        file.sync_all().map_err(|e| error(e, "sync"))?;
        drop(file);
        std::fs::rename(&temporary.path, &path)
            .map_err(|e| error(e, &format!("replace {}", path.display())))?;
        temporary.committed = true;
        if let Some(parent) = path.parent()
            && let Ok(directory) = File::open(parent)
        {
            let _ = directory.sync_all();
        }
        Ok(())
    })
    .await?;
    Ok(written)
}

/// Replaces `target`'s contents with the staged data, as `open(2)` with
/// O_TRUNC and a write would.
fn overwrite(mut staged: File, mut target: File, path: &Path) -> Result<(), ConnectError> {
    let context = format!("overwrite {}", path.display());
    staged
        .seek(SeekFrom::Start(0))
        .map_err(|e| error(e, "rewind the staged data"))?;
    target.set_len(0).map_err(|e| error(e, &context))?;
    std::io::copy(&mut staged, &mut target).map_err(|e| error(e, &context))?;
    target.sync_all().map_err(|e| error(e, "sync"))
}

pub(super) fn make_directory(path: &Path, parents: bool) -> Result<(), ConnectError> {
    let result = if parents {
        std::fs::create_dir_all(path)
    } else {
        std::fs::create_dir(path)
    };
    result.map_err(|e| error(e, &format!("create {}", path.display())))
}
