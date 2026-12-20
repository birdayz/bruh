//! Filesystem operations for coordinators, such as Node's `fs` in scripts
//! (RFC 0024).
//!
//! A coordinator never touches the filesystem itself. It asks its host, which
//! admits each operation that names a path as the tool it amounts to — reading
//! as `read`, changing anything as `write` — with the agent's catalog and
//! gates ([`crate::execution`]), then runs it through that tool's
//! [`FileSystem`]. A file opened by an admitted `open` is a handle in the
//! execution's [`Files`] table; reading, writing, `fstat`, `fsync`, `dup` and
//! `close` through it need no further admission, while handle mutations
//! (`fchmod`, `fchown`, `futimes`, `ftruncate`) require `write` authority and
//! admit read-only handles as `write`. Handles close when the execution ends.
//!
//! Errors are POSIX errno values with the system call and paths, so a guest
//! can build its platform's error shapes (Node's `uvException`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::tool::ToolCtx;

/// What an operation needs: to read, or to change the filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

/// Seconds and nanoseconds since the epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Time {
    pub sec: i64,
    pub nsec: i64,
}

/// One filesystem operation. Paths are absolute or relative to the agent's
/// working directory; `fd`s are handles from [`Request::Open`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// POSIX `open(2)` flags and creation mode.
    Open {
        path: PathBuf,
        flags: i32,
        mode: u32,
    },
    /// Another owned handle to the same open file description. Closing either
    /// handle does not close the other; current offset and flags are shared.
    Dup {
        fd: u64,
    },
    Close {
        fd: u64,
    },
    /// At `position`, or the handle's current offset (advancing it).
    Read {
        fd: u64,
        length: usize,
        position: Option<u64>,
    },
    Write {
        fd: u64,
        data: Vec<u8>,
        position: Option<u64>,
    },
    Fstat {
        fd: u64,
    },
    Ftruncate {
        fd: u64,
        length: u64,
    },
    Fsync {
        fd: u64,
        data_only: bool,
    },
    Fchmod {
        fd: u64,
        mode: u32,
    },
    Fchown {
        fd: u64,
        uid: u32,
        gid: u32,
    },
    Futimes {
        fd: u64,
        atime: Time,
        mtime: Time,
    },
    Stat {
        path: PathBuf,
    },
    Lstat {
        path: PathBuf,
    },
    Statfs {
        path: PathBuf,
    },
    /// `access(2)` with `F_OK`/`R_OK`/`W_OK`/`X_OK` bits. Reads either way:
    /// it only asks.
    Access {
        path: PathBuf,
        mode: i32,
    },
    ReadDir {
        path: PathBuf,
    },
    ReadLink {
        path: PathBuf,
    },
    RealPath {
        path: PathBuf,
    },
    /// `open` with `flags` and `mode`, write all of `data`, close.
    WriteFile {
        path: PathBuf,
        data: Vec<u8>,
        flags: i32,
        mode: u32,
    },
    Mkdir {
        path: PathBuf,
        mode: u32,
        recursive: bool,
    },
    Mkdtemp {
        prefix: PathBuf,
    },
    Rmdir {
        path: PathBuf,
    },
    Unlink {
        path: PathBuf,
    },
    /// `rm -r`-like: removes a file or, when `recursive`, a tree. `force`
    /// ignores a missing path.
    Rm {
        path: PathBuf,
        recursive: bool,
        force: bool,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    Link {
        from: PathBuf,
        to: PathBuf,
    },
    Symlink {
        target: PathBuf,
        path: PathBuf,
    },
    /// `COPYFILE_EXCL` (1) refuses an existing destination.
    CopyFile {
        from: PathBuf,
        to: PathBuf,
        flags: i32,
    },
    Chmod {
        path: PathBuf,
        mode: u32,
    },
    Chown {
        path: PathBuf,
        uid: u32,
        gid: u32,
        follow: bool,
    },
    Utimes {
        path: PathBuf,
        atime: Time,
        mtime: Time,
        follow: bool,
    },
    /// Watch a path for changes: admitted as a read. Its events stream
    /// through [`FileSystem::watch`], not [`FileSystem::run`].
    Watch {
        path: PathBuf,
    },
}

fn open_writes(flags: i32) -> bool {
    flags & libc::O_ACCMODE != libc::O_RDONLY
        || flags & (libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND) != 0
}

impl Request {
    /// The operation's name, as Node's syscall field names it.
    pub fn syscall(&self) -> &'static str {
        match self {
            Self::Open { .. } => "open",
            Self::Dup { .. } => "dup",
            Self::Close { .. } => "close",
            Self::Read { .. } => "read",
            Self::Write { .. } => "write",
            Self::Fstat { .. } => "fstat",
            Self::Ftruncate { .. } => "ftruncate",
            Self::Fsync {
                data_only: false, ..
            } => "fsync",
            Self::Fsync {
                data_only: true, ..
            } => "fdatasync",
            Self::Fchmod { .. } => "fchmod",
            Self::Fchown { .. } => "fchown",
            Self::Futimes { .. } => "futime",
            Self::Stat { .. } => "stat",
            Self::Lstat { .. } => "lstat",
            Self::Statfs { .. } => "statfs",
            Self::Access { .. } => "access",
            Self::ReadDir { .. } => "scandir",
            Self::ReadLink { .. } => "readlink",
            Self::RealPath { .. } => "realpath",
            Self::WriteFile { .. } => "open",
            Self::Mkdir { .. } => "mkdir",
            Self::Mkdtemp { .. } => "mkdtemp",
            Self::Rmdir { .. } => "rmdir",
            Self::Unlink { .. } => "unlink",
            Self::Rm { .. } => "rm",
            Self::Rename { .. } => "rename",
            Self::Link { .. } => "link",
            Self::Symlink { .. } => "symlink",
            Self::CopyFile { .. } => "copyfile",
            Self::Chmod { .. } => "chmod",
            Self::Chown { follow: true, .. } => "chown",
            Self::Chown { follow: false, .. } => "lchown",
            Self::Utimes { follow: true, .. } => "utime",
            Self::Utimes { follow: false, .. } => "lutime",
            Self::Watch { .. } => "watch",
        }
    }

    /// What each path stored directly in `self` needs. Handle-only operations
    /// return empty here, and `Symlink` lists only the link path; the
    /// execution host additionally admits resolved symlink targets and handle
    /// mutations (`fchmod`, `fchown`, `futimes`, `ftruncate`) on read-only
    /// handles as `write`. A copy reads its source and writes its destination.
    pub fn admissions(&self) -> Vec<(Access, &Path)> {
        use Access::{Read, Write};
        match self {
            Self::Open { path, flags, .. } => {
                vec![(if open_writes(*flags) { Write } else { Read }, path)]
            }
            Self::Stat { path }
            | Self::Lstat { path }
            | Self::Statfs { path }
            | Self::Access { path, .. }
            | Self::ReadDir { path }
            | Self::ReadLink { path }
            | Self::RealPath { path }
            | Self::Watch { path } => vec![(Read, path)],
            Self::WriteFile { path, .. }
            | Self::Mkdir { path, .. }
            | Self::Rmdir { path }
            | Self::Unlink { path }
            | Self::Rm { path, .. }
            | Self::Chmod { path, .. }
            | Self::Chown { path, .. }
            | Self::Utimes { path, .. } => vec![(Write, path)],
            Self::Mkdtemp { prefix } => vec![(Write, prefix)],
            Self::Rename { from, to } | Self::Link { from, to } => vec![(Write, from), (Write, to)],
            Self::Symlink { path, .. } => vec![(Write, path)],
            Self::CopyFile { from, to, .. } => vec![(Read, from), (Write, to)],
            Self::Dup { .. }
            | Self::Close { .. }
            | Self::Read { .. }
            | Self::Write { .. }
            | Self::Fstat { .. }
            | Self::Ftruncate { .. }
            | Self::Fsync { .. }
            | Self::Fchmod { .. }
            | Self::Fchown { .. }
            | Self::Futimes { .. } => Vec::new(),
        }
    }

    /// Files whose content this operation may change, to snapshot before it
    /// runs: what a write-mode `open` or `writeFile` targets, what is removed
    /// or renamed away, and a copy's or link's destination. Directories and
    /// metadata changes are not content.
    pub fn changes(&self) -> Vec<&Path> {
        match self {
            Self::Open { path, .. } => match self.admissions().first() {
                Some((Access::Write, _)) => vec![path],
                _ => Vec::new(),
            },
            Self::WriteFile { path, .. } | Self::Unlink { path } | Self::Rm { path, .. } => {
                vec![path]
            }
            Self::Rename { from, to } => vec![from, to],
            Self::CopyFile { to, .. } | Self::Link { to, .. } => vec![to],
            _ => Vec::new(),
        }
    }

    /// The first and second path the operation names, for errors.
    fn paths(&self) -> (Option<&Path>, Option<&Path>) {
        match self {
            Self::Rename { from, to }
            | Self::Link { from, to }
            | Self::CopyFile { from, to, .. } => (Some(from), Some(to)),
            Self::Symlink { target, path } => (Some(target), Some(path)),
            other => (other.admissions().first().map(|(_, path)| *path), None),
        }
    }
}

/// `stat(2)`, as Node's `Stats` holds it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    pub dev: u64,
    pub mode: u32,
    pub nlink: u64,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pub blksize: u64,
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: Time,
    pub mtime: Time,
    pub ctime: Time,
    pub birthtime: Time,
}

/// `statfs(2)`, as Node's `StatFs` holds it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Statfs {
    pub kind: u64,
    pub bsize: u64,
    /// Fragment size (`f_frsize`).
    pub frsize: u64,
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
}

/// A directory entry and its `d_type`-style kind: 0 unknown, 1 file, 2 dir,
/// 3 link, 4 fifo, 5 socket, 6 char device, 7 block device (libuv's
/// `uv_dirent_type_t`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: Vec<u8>,
    pub kind: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    Done,
    Fd(u64),
    Bytes(Vec<u8>),
    Count(usize),
    Stat(Stat),
    Statfs(Statfs),
    Entries(Vec<Entry>),
    /// A path as bytes (readlink, realpath, mkdtemp, mkdir's first created).
    Path(Vec<u8>),
    /// `mkdir -p` that created nothing.
    Nothing,
}

/// Why an operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not admitted: no such tool, a gate refused, the session changed.
    Denied(String),
    /// The operation ran and the system refused it.
    Os {
        errno: i32,
        syscall: &'static str,
        path: Option<Vec<u8>>,
        dest: Option<Vec<u8>>,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(reason) => write!(f, "{reason}"),
            Self::Os {
                errno,
                syscall,
                path,
                ..
            } => {
                write!(
                    f,
                    "{syscall}: {}",
                    std::io::Error::from_raw_os_error(*errno)
                )?;
                if let Some(path) = path {
                    write!(f, " '{}'", String::from_utf8_lossy(path))?;
                }
                Ok(())
            }
        }
    }
}

/// The files one execution has open. Dropping it closes them.
#[derive(Clone, Default)]
pub struct Files(Arc<Mutex<FileTable>>);

#[derive(Clone)]
struct OpenFile {
    file: Arc<std::fs::File>,
    path: PathBuf,
    write_admitted: bool,
}

#[derive(Default)]
struct FileTable {
    next: u64,
    open: HashMap<u64, OpenFile>,
}

impl Files {
    fn insert(&self, file: std::fs::File, path: PathBuf, write_admitted: bool) -> u64 {
        let mut table = self.0.lock().unwrap();
        // Node's first user descriptor is 3; keep that look.
        table.next = table.next.max(3);
        let fd = table.next;
        table.next += 1;
        table.open.insert(
            fd,
            OpenFile {
                file: Arc::new(file),
                path,
                write_admitted,
            },
        );
        fd
    }
    fn duplicate(&self, fd: u64) -> Option<u64> {
        let mut table = self.0.lock().unwrap();
        let entry = table.open.get(&fd)?.clone();
        let duplicate = table.next;
        table.next += 1;
        table.open.insert(duplicate, entry);
        Some(duplicate)
    }
    fn get(&self, fd: u64) -> Option<Arc<std::fs::File>> {
        self.0
            .lock()
            .unwrap()
            .open
            .get(&fd)
            .map(|entry| entry.file.clone())
    }
    pub(crate) fn meta(&self, fd: u64) -> Option<(PathBuf, bool)> {
        self.0
            .lock()
            .unwrap()
            .open
            .get(&fd)
            .map(|entry| (entry.path.clone(), entry.write_admitted))
    }
    fn remove(&self, fd: u64) -> Option<Arc<std::fs::File>> {
        self.0
            .lock()
            .unwrap()
            .open
            .remove(&fd)
            .map(|entry| entry.file)
    }
}

/// Filesystem operations under a tool's authority. Core admits each request
/// (catalog, gates, generation) before the implementation sees it.
#[async_trait]
pub trait FileSystem: Send + Sync {
    /// Whether paths really name controller-local files, permitting local diff
    /// snapshots. Remote, ambiguous and rejecting routes must leave this false:
    /// a denied operation must not read a same-named controller/SSHFS file.
    fn uses_local_paths(&self) -> bool {
        false
    }
    async fn run(&self, request: Request, ctx: &ToolCtx, files: &Files) -> Result<Response, Error>;
    /// Watch `path` for changes until the returned [`Watch`] is dropped.
    async fn watch(&self, path: PathBuf, ctx: &ToolCtx) -> Result<Watch, Error> {
        let _ = (path, ctx);
        Err(Error::Os {
            errno: libc::ENOSYS,
            syscall: "watch",
            path: None,
            dest: None,
        })
    }
}

/// One change libuv's `uv_fs_event` reports: a rename (anything but a
/// content or attribute change), a change, or both, and the name of the
/// entry within a watched directory (the watched file's own name otherwise).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchEvent {
    pub rename: bool,
    pub change: bool,
    pub filename: Option<Vec<u8>>,
}

/// A running watch. Dropping it stops watching.
pub struct Watch {
    pub events: tokio::sync::mpsc::UnboundedReceiver<WatchEvent>,
    /// Its write end closes on drop, which wakes and ends the reader.
    _stop: std::os::fd::OwnedFd,
}

/// Watch `path` (relative to `cwd`) on this computer with inotify, as libuv
/// does on Linux: the watched entry and, for a directory, its entries.
#[cfg(target_os = "linux")]
pub fn watch_local(path: &Path, cwd: &Path) -> Result<Watch, Error> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let given = path.as_os_str().as_bytes().to_vec();
    let failed = |errno: i32| Error::Os {
        errno,
        syscall: "watch",
        path: Some(given.clone()),
        dest: None,
    };
    let last = || {
        std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO)
    };
    let full = std::ffi::CString::new(cwd.join(path).into_os_string().into_encoded_bytes())
        .map_err(|_| failed(libc::EINVAL))?;
    // SAFETY: plain syscalls on descriptors this function owns.
    let inotify = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if inotify < 0 {
        return Err(failed(last()));
    }
    let inotify = unsafe { OwnedFd::from_raw_fd(inotify) };
    let mask = libc::IN_ATTRIB
        | libc::IN_CREATE
        | libc::IN_MODIFY
        | libc::IN_DELETE
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO;
    if unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), full.as_ptr(), mask) } < 0 {
        return Err(failed(last()));
    }
    let mut pipe = [0; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(failed(last()));
    }
    let (stop_read, stop_write) =
        unsafe { (OwnedFd::from_raw_fd(pipe[0]), OwnedFd::from_raw_fd(pipe[1])) };
    // The watched entry's own name, for events on it rather than in it.
    let own = Path::new(std::ffi::OsStr::from_bytes(&given))
        .file_name()
        .map(|name| name.as_bytes().to_vec());
    let (sender, events) = tokio::sync::mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("fs-watch".into())
        .spawn(move || {
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let mut fds = [
                    libc::pollfd {
                        fd: inotify.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: stop_read.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: two valid pollfds.
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if ready < 0 {
                    if last() == libc::EINTR {
                        continue;
                    }
                    return;
                }
                if fds[1].revents != 0 || sender.is_closed() {
                    return;
                }
                let read = unsafe {
                    libc::read(
                        inotify.as_raw_fd(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                if read <= 0 {
                    continue;
                }
                let mut at = 0;
                let header = std::mem::size_of::<libc::inotify_event>();
                while at + header <= read as usize {
                    // SAFETY: the kernel wrote whole events into the buffer.
                    let event: libc::inotify_event =
                        unsafe { std::ptr::read_unaligned(buffer[at..].as_ptr().cast()) };
                    let name = &buffer[at + header..at + header + event.len as usize];
                    let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
                    at += header + event.len as usize;
                    let changes = libc::IN_ATTRIB | libc::IN_MODIFY;
                    let filename = if name.is_empty() {
                        own.clone()
                    } else {
                        Some(name.to_vec())
                    };
                    let watched = WatchEvent {
                        change: event.mask & changes != 0,
                        rename: event.mask & !changes != 0,
                        filename,
                    };
                    if sender.send(watched).is_err() {
                        return;
                    }
                }
            }
        })
        .map_err(|_| failed(libc::EAGAIN))?;
    Ok(Watch {
        events,
        _stop: stop_write,
    })
}

#[cfg(not(target_os = "linux"))]
pub fn watch_local(path: &Path, _cwd: &Path) -> Result<Watch, Error> {
    use std::os::unix::ffi::OsStrExt;
    Err(Error::Os {
        errno: libc::ENOSYS,
        syscall: "watch",
        path: Some(path.as_os_str().as_bytes().to_vec()),
        dest: None,
    })
}

/// This computer's filesystem, relative to the agent's working directory.
pub struct Local;

#[async_trait]
impl FileSystem for Local {
    fn uses_local_paths(&self) -> bool {
        true
    }
    async fn run(&self, request: Request, ctx: &ToolCtx, files: &Files) -> Result<Response, Error> {
        let cwd = ctx.cwd.clone();
        let files = files.clone();
        tokio::task::spawn_blocking(move || run_local(request, &cwd, &files))
            .await
            .unwrap_or_else(|_| Err(Error::Denied("filesystem operation panicked".into())))
    }
    async fn watch(&self, path: PathBuf, ctx: &ToolCtx) -> Result<Watch, Error> {
        watch_local(&path, &ctx.cwd)
    }
}

/// Run `request` on this computer, blocking.
pub fn run_local(request: Request, cwd: &Path, files: &Files) -> Result<Response, Error> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let syscall = request.syscall();
    let (first, second) = request.paths();
    let failed = |error: std::io::Error| Error::Os {
        errno: error.raw_os_error().unwrap_or(libc::EIO),
        syscall,
        path: first.map(|path| path.as_os_str().as_bytes().to_vec()),
        dest: second.map(|path| path.as_os_str().as_bytes().to_vec()),
    };
    let bad_fd = || Error::Os {
        errno: libc::EBADF,
        syscall,
        path: None,
        dest: None,
    };
    let abs = |path: &Path| cwd.join(path);
    let bytes = |path: &Path| path.as_os_str().as_bytes().to_vec();
    Ok(match &request {
        Request::Open { path, flags, mode } => Response::Fd(files.insert(
            open(&abs(path), *flags, *mode).map_err(failed)?,
            path.clone(),
            open_writes(*flags),
        )),
        Request::Dup { fd } => Response::Fd(files.duplicate(*fd).ok_or_else(bad_fd)?),
        Request::Close { fd } => {
            files.remove(*fd).ok_or_else(bad_fd)?;
            Response::Done
        }
        Request::Read {
            fd,
            length,
            position,
        } => {
            let file = files.get(*fd).ok_or_else(bad_fd)?;
            let mut buffer = vec![0; *length];
            let read = read(&file, &mut buffer, *position).map_err(failed)?;
            buffer.truncate(read);
            Response::Bytes(buffer)
        }
        Request::Write { fd, data, position } => {
            let file = files.get(*fd).ok_or_else(bad_fd)?;
            Response::Count(write(&file, data, *position).map_err(failed)?)
        }
        Request::Fstat { fd } => Response::Stat(stat_of(
            &files
                .get(*fd)
                .ok_or_else(bad_fd)?
                .metadata()
                .map_err(failed)?,
        )),
        Request::Ftruncate { fd, length } => {
            files
                .get(*fd)
                .ok_or_else(bad_fd)?
                .set_len(*length)
                .map_err(failed)?;
            Response::Done
        }
        Request::Fsync { fd, data_only } => {
            let file = files.get(*fd).ok_or_else(bad_fd)?;
            if *data_only {
                file.sync_data()
            } else {
                file.sync_all()
            }
            .map_err(failed)?;
            Response::Done
        }
        Request::Fchmod { fd, mode } => {
            use std::os::unix::fs::PermissionsExt;
            let file = files.get(*fd).ok_or_else(bad_fd)?;
            file.set_permissions(std::fs::Permissions::from_mode(*mode))
                .map_err(failed)?;
            Response::Done
        }
        Request::Fchown { fd, uid, gid } => {
            let file = files.get(*fd).ok_or_else(bad_fd)?;
            std::os::unix::fs::fchown(&*file, Some(*uid), Some(*gid)).map_err(failed)?;
            Response::Done
        }
        Request::Futimes { fd, atime, mtime } => {
            let file = files.get(*fd).ok_or_else(bad_fd)?;
            file.set_times(times(*atime, *mtime)).map_err(failed)?;
            Response::Done
        }
        Request::Stat { path } => {
            Response::Stat(stat_of(&std::fs::metadata(abs(path)).map_err(failed)?))
        }
        Request::Lstat { path } => Response::Stat(stat_of(
            &std::fs::symlink_metadata(abs(path)).map_err(failed)?,
        )),
        Request::Statfs { path } => Response::Statfs(statfs(&abs(path)).map_err(failed)?),
        Request::Access { path, mode } => {
            let path = std::ffi::CString::new(abs(path).into_os_string().into_vec())
                .map_err(|_| failed(std::io::Error::from_raw_os_error(libc::EINVAL)))?;
            // SAFETY: a valid C string and plain integer mode.
            if unsafe { libc::access(path.as_ptr(), *mode) } != 0 {
                return Err(failed(std::io::Error::last_os_error()));
            }
            Response::Done
        }
        Request::ReadDir { path } => {
            let mut entries = Vec::new();
            for entry in std::fs::read_dir(abs(path)).map_err(failed)? {
                let entry = entry.map_err(failed)?;
                let kind = entry.file_type().map(kind_of).unwrap_or(0);
                entries.push(Entry {
                    name: entry.file_name().as_bytes().to_vec(),
                    kind,
                });
            }
            Response::Entries(entries)
        }
        Request::ReadLink { path } => {
            Response::Path(bytes(&std::fs::read_link(abs(path)).map_err(failed)?))
        }
        Request::RealPath { path } => {
            Response::Path(bytes(&std::fs::canonicalize(abs(path)).map_err(failed)?))
        }
        Request::WriteFile {
            path,
            data,
            flags,
            mode,
        } => {
            let file = open(&abs(path), *flags, *mode).map_err(failed)?;
            let mut written = 0;
            while written < data.len() {
                written += write(&file, &data[written..], None).map_err(failed)?;
            }
            Response::Done
        }
        Request::Mkdir {
            path,
            mode,
            recursive,
        } => {
            use std::os::unix::fs::DirBuilderExt;
            let given = path.as_path();
            let path = abs(path);
            if *recursive {
                // The first directory created, as Node reports it: a prefix
                // of the path as given, relative if it was.
                let mut first = None;
                let mut ancestor = given;
                while !ancestor.as_os_str().is_empty() && !abs(ancestor).exists() {
                    first = Some(ancestor.to_path_buf());
                    match ancestor.parent() {
                        Some(parent) => ancestor = parent,
                        None => break,
                    }
                }
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(*mode)
                    .create(&path)
                    .map_err(failed)?;
                match first {
                    Some(first) => Response::Path(bytes(&first)),
                    None => Response::Nothing,
                }
            } else {
                std::fs::DirBuilder::new()
                    .mode(*mode)
                    .create(&path)
                    .map_err(failed)?;
                Response::Done
            }
        }
        Request::Mkdtemp { prefix } => {
            let mut template = abs(prefix).into_os_string().into_vec();
            template.extend_from_slice(b"XXXXXX\0");
            // SAFETY: a NUL-terminated buffer mkdtemp rewrites in place.
            let made = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
            if made.is_null() {
                return Err(failed(std::io::Error::last_os_error()));
            }
            template.pop();
            Response::Path(template)
        }
        Request::Rmdir { path } => {
            std::fs::remove_dir(abs(path)).map_err(failed)?;
            Response::Done
        }
        Request::Unlink { path } => {
            std::fs::remove_file(abs(path)).map_err(failed)?;
            Response::Done
        }
        Request::Rm {
            path,
            recursive,
            force,
        } => {
            let path = abs(path);
            let result = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() && *recursive => std::fs::remove_dir_all(&path),
                Ok(meta) if meta.is_dir() => Err(std::io::Error::from_raw_os_error(libc::EISDIR)),
                Ok(_) => std::fs::remove_file(&path),
                Err(error) => Err(error),
            };
            match result {
                Err(error) if *force && error.kind() == std::io::ErrorKind::NotFound => {}
                other => other.map_err(failed)?,
            }
            Response::Done
        }
        Request::Rename { from, to } => {
            std::fs::rename(abs(from), abs(to)).map_err(failed)?;
            Response::Done
        }
        Request::Link { from, to } => {
            std::fs::hard_link(abs(from), abs(to)).map_err(failed)?;
            Response::Done
        }
        Request::Symlink { target, path } => {
            // The target is stored as given: a relative link stays relative.
            std::os::unix::fs::symlink(target, abs(path)).map_err(failed)?;
            Response::Done
        }
        Request::CopyFile { from, to, flags } => {
            let to = abs(to);
            if flags & 1 != 0 && std::fs::symlink_metadata(&to).is_ok() {
                return Err(failed(std::io::Error::from_raw_os_error(libc::EEXIST)));
            }
            std::fs::copy(abs(from), &to).map_err(failed)?;
            Response::Done
        }
        Request::Chmod { path, mode } => {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(abs(path), std::fs::Permissions::from_mode(*mode))
                .map_err(failed)?;
            Response::Done
        }
        Request::Chown {
            path,
            uid,
            gid,
            follow,
        } => {
            if *follow {
                std::os::unix::fs::chown(abs(path), Some(*uid), Some(*gid))
            } else {
                std::os::unix::fs::lchown(abs(path), Some(*uid), Some(*gid))
            }
            .map_err(failed)?;
            Response::Done
        }
        Request::Utimes {
            path,
            atime,
            mtime,
            follow,
        } => {
            utimes(&abs(path), *atime, *mtime, *follow).map_err(failed)?;
            Response::Done
        }
        // Watches stream through `watch_local`.
        Request::Watch { .. } => {
            return Err(failed(std::io::Error::from_raw_os_error(libc::EINVAL)));
        }
    })
}

fn open(path: &Path, flags: i32, mode: u32) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let access = flags & libc::O_ACCMODE;
    std::fs::OpenOptions::new()
        .read(access == libc::O_RDONLY || access == libc::O_RDWR)
        .write(access == libc::O_WRONLY || access == libc::O_RDWR)
        // The access mode and creation bits are what std models; the rest
        // (O_APPEND, O_EXCL, O_SYNC, ...) pass through as given.
        .custom_flags(flags & !libc::O_ACCMODE)
        .mode(mode)
        .open(path)
}

fn read(file: &std::fs::File, buffer: &mut [u8], position: Option<u64>) -> std::io::Result<usize> {
    use std::io::Read;
    use std::os::unix::fs::FileExt;
    match position {
        Some(position) => file.read_at(buffer, position),
        None => (&*file).read(buffer),
    }
}

fn write(file: &std::fs::File, data: &[u8], position: Option<u64>) -> std::io::Result<usize> {
    use std::io::Write;
    use std::os::unix::fs::FileExt;
    match position {
        Some(position) => file.write_at(data, position),
        None => (&*file).write(data),
    }
}

fn kind_of(kind: std::fs::FileType) -> u8 {
    use std::os::unix::fs::FileTypeExt;
    if kind.is_file() {
        1
    } else if kind.is_dir() {
        2
    } else if kind.is_symlink() {
        3
    } else if kind.is_fifo() {
        4
    } else if kind.is_socket() {
        5
    } else if kind.is_char_device() {
        6
    } else if kind.is_block_device() {
        7
    } else {
        0
    }
}

fn stat_of(meta: &std::fs::Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt;
    let birthtime = meta
        .created()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| Time {
            sec: since.as_secs() as i64,
            nsec: i64::from(since.subsec_nanos()),
        })
        // Without a birth time, libuv reports the change time.
        .unwrap_or(Time {
            sec: meta.ctime(),
            nsec: meta.ctime_nsec(),
        });
    Stat {
        dev: meta.dev(),
        mode: meta.mode(),
        nlink: meta.nlink(),
        uid: meta.uid(),
        gid: meta.gid(),
        rdev: meta.rdev(),
        blksize: meta.blksize(),
        ino: meta.ino(),
        size: meta.size(),
        blocks: meta.blocks(),
        atime: Time {
            sec: meta.atime(),
            nsec: meta.atime_nsec(),
        },
        mtime: Time {
            sec: meta.mtime(),
            nsec: meta.mtime_nsec(),
        },
        ctime: Time {
            sec: meta.ctime(),
            nsec: meta.ctime_nsec(),
        },
        birthtime,
    }
}

fn statfs(path: &Path) -> std::io::Result<Statfs> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: zeroed POD out-parameter and a valid C string.
    let mut out: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(path.as_ptr(), &mut out) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok(Statfs {
        kind: out.f_type as u64,
        bsize: out.f_bsize as u64,
        // macOS's statfs has no f_frsize; its f_bsize is the fundamental block size.
        #[cfg(not(target_os = "macos"))]
        frsize: out.f_frsize as u64,
        #[cfg(target_os = "macos")]
        frsize: out.f_bsize as u64,
        blocks: out.f_blocks as u64,
        bfree: out.f_bfree as u64,
        bavail: out.f_bavail as u64,
        files: out.f_files as u64,
        ffree: out.f_ffree as u64,
    })
}

fn system_time(time: Time) -> std::time::SystemTime {
    let since = std::time::Duration::new(
        time.sec.unsigned_abs(),
        time.nsec.clamp(0, 999_999_999) as u32,
    );
    if time.sec >= 0 {
        std::time::UNIX_EPOCH + since
    } else {
        std::time::UNIX_EPOCH - since
    }
}

fn times(atime: Time, mtime: Time) -> std::fs::FileTimes {
    std::fs::FileTimes::new()
        .set_accessed(system_time(atime))
        .set_modified(system_time(mtime))
}

fn utimes(path: &Path, atime: Time, mtime: Time, follow: bool) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let spec = |time: Time| libc::timespec {
        tv_sec: time.sec as libc::time_t,
        tv_nsec: time.nsec as _,
    };
    let both = [spec(atime), spec(mtime)];
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    // SAFETY: a valid C string and two timespecs.
    if unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), both.as_ptr(), flags) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) mod changes;

#[cfg(test)]
mod tests;
