//! Durable scratch ownership, separate from model-writable content.
//!
//! `<root>/<sha256(canonical journal path)>/` is the writable root, where
//! `<root>` is `<home>/scratch` unless configured elsewhere.
//! The sibling `<hash>.owner` contains the versioned journal identity and is
//! never inside that root. `.lock` serializes publication across processes;
//! neither file nor content is removed on drop. A partial owner write after a
//! crash is refused, never guessed or silently reassociated.

use std::path::Path;

use anyhow::Result;
use bruh_core::session::SessionWriter;

/// Add lazy durable scratch to an existing, persisted journal writer. This
/// captures its identity without creating scratch directories. Call only after
/// a deferred journal has materialized; deferred writers should forward their
/// `scratchpad` method to this writer rather than allocating on open.
///
/// The trusted configured application home is canonicalized once; paths below
/// it are allocated with no-follow filesystem operations on Unix. Other
/// platforms leave scratch unavailable.
pub fn with_scratchpad(
    writer: Box<dyn SessionWriter>,
    home: &Path,
) -> Result<Box<dyn SessionWriter>> {
    with_scratchpad_in(writer, &home.join("scratch"))
}

/// [`with_scratchpad`] with scratch roots below `root` (normally
/// `<home>/scratch`). The trusted parent of `root` must exist and is
/// canonicalized once; `root` itself is created private on first use and,
/// like everything below it, opened without following symlinks.
pub fn with_scratchpad_in(
    writer: Box<dyn SessionWriter>,
    root: &Path,
) -> Result<Box<dyn SessionWriter>> {
    #[cfg(unix)]
    {
        unix::wrap(writer, root)
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        Ok(writer)
    }
}

#[cfg(unix)]
mod unix {
    use std::ffi::{CStr, CString};
    use std::fs::{File, Metadata};
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Component, Path, PathBuf};
    use std::sync::Mutex;
    use std::time::UNIX_EPOCH;

    use anyhow::{Context, Result, ensure};
    use bruh_core::session::{SessionRecord, SessionWriter};
    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Owner {
        version: u32,
        journal: PathBuf,
        device: u64,
        inode: u64,
        // Birth time distinguishes inode reuse after the last handle closes.
        // It is unavailable on some filesystems; device/inode remain the OS
        // filesystem identity there, as in the journal's writer lease.
        created: Option<u128>,
    }

    impl Owner {
        fn read(journal: &Path, metadata: &Metadata) -> Result<Self> {
            ensure!(metadata.is_file(), "scratch journal must be a regular file");
            Ok(Self {
                version: 1,
                journal: journal.to_path_buf(),
                device: metadata.dev(),
                inode: metadata.ino(),
                created: metadata
                    .created()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok().map(|d| d.as_nanos())),
            })
        }

        /// Whether persisted metadata from an earlier process names this
        /// journal. Device numbers of btrfs subvolumes, NFS and overlay mounts
        /// are assigned at mount time and change across reboots, so with a birth
        /// time the inode and birth time identify the file. Without one, the
        /// device number is all that tells inode reuse apart: compare it and fail
        /// closed after a remount rather than adopt another journal's files.
        fn persisted_as(&self, saved: &Owner) -> bool {
            self.version == saved.version
                && self.journal == saved.journal
                && self.inode == saved.inode
                && self.created == saved.created
                && (self.created.is_some() || self.device == saved.device)
        }
    }

    struct Writer {
        inner: Box<dyn SessionWriter>,
        /// The canonical parent of the scratch container, and its name there.
        home: PathBuf,
        container: CString,
        owner: Owner,
        // Pin the inode for the lifetime of this writer, including replacements
        // that unlink its path. This descriptor does not take a second lease.
        _journal: File,
        key: String,
        synced: Mutex<Option<Synced>>,
    }

    struct Synced {
        home: File,
        scratch: Stamp,
        owner: Stamp,
        content: Stamp,
    }

    // Keep an open handle so the inode cannot be reused under the cache,
    // and record ctime so renaming it away and back invalidates the stamp.
    struct Stamp {
        file: File,
        changed: (i64, i64),
    }

    impl Stamp {
        fn new(file: File) -> Result<Self> {
            let md = file.metadata()?;
            Ok(Self {
                file,
                changed: (md.ctime(), md.ctime_nsec()),
            })
        }

        fn unchanged(&self, current: &Self) -> Result<bool> {
            Ok(self.changed == current.changed && same_file(&self.file, &current.file)?)
        }
    }

    pub(super) fn wrap(
        mut writer: Box<dyn SessionWriter>,
        root: &Path,
    ) -> Result<Box<dyn SessionWriter>> {
        let (Some(home), Some(container)) = (root.parent(), root.file_name()) else {
            anyhow::bail!("scratch directory needs a parent: {}", root.display());
        };
        ensure!(
            container != "." && container != "..",
            "scratch directory must be named: {}",
            root.display()
        );
        writer.sync()?;
        let original = super::super::absolute(writer.path())?;
        let journal = open_path(&original, false)?;
        let canonical = original.canonicalize()?;
        let pinned = Owner::read(&canonical, &journal.metadata()?)?;
        ensure!(
            Owner::read(&canonical, &open_path(&canonical, false)?.metadata()?)? == pinned,
            "scratch journal changed while opening"
        );
        writer.sync()?;
        Ok(Box::new(Writer {
            inner: writer,
            home: home
                .canonicalize()
                .with_context(|| format!("resolve scratch parent {}", home.display()))?,
            container: CString::new(container.as_bytes())?,
            key: format!("{:x}", Sha256::digest(canonical.as_os_str().as_bytes())),
            owner: pinned,
            _journal: journal,
            synced: Mutex::default(),
        }))
    }

    impl SessionWriter for Writer {
        fn path(&self) -> &Path {
            self.inner.path()
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            self.inner.append_records(records)
        }
        fn sync(&mut self) -> Result<()> {
            self.inner.sync()
        }
        fn durable_inbox(&self) -> Option<std::sync::Arc<dyn bruh_core::session::DurableInbox>> {
            self.inner.durable_inbox()
        }
        fn set_working(&mut self, working: bool) -> Result<()> {
            self.inner.set_working(working)
        }
        fn call_log(&self) -> Option<std::sync::Arc<dyn bruh_core::call_log::CallLog>> {
            self.inner.call_log()
        }
        fn scratchpad(&self) -> Result<Option<PathBuf>> {
            self.allocate()
                .map(Some)
                .context("allocate session scratchpad")
        }
    }

    impl Writer {
        fn check_journal(&self) -> Result<()> {
            ensure!(
                Owner::read(
                    &self.owner.journal,
                    &open_path(&self.owner.journal, false)?.metadata()?
                )? == self.owner,
                "scratch journal was replaced while open"
            );
            Ok(())
        }

        fn allocate(&self) -> Result<PathBuf> {
            self.check_journal()?;
            let mut last = self.synced.lock().unwrap();
            let home = open_path(&self.home, true)?;
            let scratch = directory(&home, &self.container)?;
            let lock = regular(&scratch, c".lock", true)?;
            lock.lock().context("lock scratch allocation")?;
            let _lease = super::super::Unlock(&lock);
            same_entry(&scratch, c".lock", &lock, false)?;
            let mut scratch = Stamp::new(scratch)?;
            let same_scratch = match &*last {
                Some(last) => same_file(&last.home, &home)? && last.scratch.unchanged(&scratch)?,
                None => false,
            };
            self.check_journal()?;
            let key = CString::new(self.key.as_str())?;
            let owner_name = CString::new(format!("{}.owner", self.key))?;
            let owner = match open_at(&scratch.file, &owner_name, libc::O_RDONLY, 0) {
                Ok(mut file) => {
                    private_metadata(&file.metadata()?, false)?;
                    // A bound also prevents accidental huge model writes in a
                    // sibling file from becoming an unbounded allocator read.
                    let mut bytes = Vec::new();
                    (&mut file).take(16 * 1024 + 1).read_to_end(&mut bytes)?;
                    ensure!(bytes.len() <= 16 * 1024, "scratch owner metadata too large");
                    let saved: Owner =
                        serde_json::from_slice(&bytes).context("invalid scratch owner metadata")?;
                    ensure!(
                        self.owner.persisted_as(&saved),
                        "scratch owner identity does not match journal"
                    );
                    same_entry(&scratch.file, &owner_name, &file, false)?;
                    Stamp::new(file)?
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // Never adopt an orphan content directory, even if empty.
                    // Only a matching persisted owner permits reuse.
                    match open_at(&scratch.file, &key, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        _ => anyhow::bail!("scratch content exists without ownership metadata"),
                    }
                    let mut file = open_at(
                        &scratch.file,
                        &owner_name,
                        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                        0o600,
                    )?;
                    private_metadata(&file.metadata()?, false)?;
                    file.write_all(&serde_json::to_vec(&self.owner)?)?;
                    file.sync_all()?;
                    sync_directory(&scratch.file)?;
                    Stamp::new(file)?
                }
                Err(error) => return Err(error.into()),
            };
            let content = Stamp::new(directory(&scratch.file, &key)?)?;
            let same_entries = match &*last {
                Some(last) => {
                    same_scratch
                        && last.owner.unchanged(&owner)?
                        && last.content.unchanged(&content)?
                }
                None => false,
            };
            if !same_entries {
                // The owner and content we just made may have changed ctime.
                // Capture it before the sync, not after a possible rename.
                scratch = Stamp::new(scratch.file)?;
                sync_directory(&home)?;
                sync_directory(&scratch.file)?;
                sync_directory(&content.file)?;
            }
            self.check_journal()?;
            // Reopen the advertised pathname, not just the anchored directory,
            // to catch a parent directory replaced during allocation.
            let path = self
                .home
                .join(std::ffi::OsStr::from_bytes(self.container.as_bytes()))
                .join(&self.key);
            let current = open_path(&path, true)?;
            ensure!(
                same_file(&content.file, &current)?,
                "scratch root was replaced during allocation"
            );
            *last = Some(Synced {
                home,
                scratch,
                owner,
                content,
            });
            Ok(path)
        }
    }

    fn sync_directory(dir: &File) -> Result<()> {
        #[cfg(test)]
        super::super::reach("scratch directory sync")?;
        Ok(dir.sync_all()?)
    }

    fn same_file(left: &File, right: &File) -> Result<bool> {
        let left = left.metadata()?;
        let right = right.metadata()?;
        Ok(left.dev() == right.dev() && left.ino() == right.ino())
    }

    fn same_entry(parent: &File, name: &CStr, file: &File, dir: bool) -> Result<()> {
        let current = open_at(
            parent,
            name,
            libc::O_RDONLY | if dir { libc::O_DIRECTORY } else { 0 },
            0,
        )?;
        ensure!(
            same_file(file, &current)?,
            "scratch entry was replaced while opening"
        );
        Ok(())
    }

    fn private_metadata(metadata: &Metadata, directory: bool) -> Result<()> {
        ensure!(
            if directory {
                metadata.is_dir()
            } else {
                metadata.is_file()
            },
            "scratch entry has the wrong file type"
        );
        // Files with extra links could expose/modify ownership through another
        // pathname. Directories naturally have multiple links.
        ensure!(
            directory || metadata.nlink() == 1,
            "scratch metadata has hard links"
        );
        // SAFETY: geteuid has no arguments or memory-safety preconditions.
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() },
            "scratch entry has a different owner"
        );
        let expected = if directory { 0o700 } else { 0o600 };
        ensure!(
            metadata.mode() & 0o7777 == expected,
            "scratch entry permissions must be {expected:o}"
        );
        Ok(())
    }

    fn regular(parent: &File, name: &CStr, create: bool) -> Result<File> {
        let file = if create {
            create_or_open(parent, name)?
        } else {
            open_at(parent, name, libc::O_RDWR, 0)?
        };
        private_metadata(&file.metadata()?, false)?;
        Ok(file)
    }

    /// Open `name`, creating it if absent. Creation is exclusive and an
    /// existing file is opened without `O_CREAT`: on macOS a plain `O_CREAT`
    /// racing another thread's creation of the same name can fail with ENOENT.
    /// A file that vanishes between the two attempts is created again.
    fn create_or_open(parent: &File, name: &CStr) -> std::io::Result<File> {
        let mut retries = 8;
        loop {
            match open_at(
                parent,
                name,
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600,
            ) {
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                created => return created,
            }
            match open_at(parent, name, libc::O_RDWR, 0) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && retries > 0 => {
                    retries -= 1;
                }
                opened => return opened,
            }
        }
    }

    fn directory(parent: &File, name: &CStr) -> Result<File> {
        // SAFETY: parent is an open directory, name is NUL-terminated, and the
        // mode has no pointer arguments. EEXIST is validated by openat below.
        let result = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
        }
        let file = open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        private_metadata(&file.metadata()?, true)?;
        same_entry(parent, name, &file, true)?;
        Ok(file)
    }

    // openat is variadic: mode_t (u16 on macOS) is passed as an unsigned int.
    #[allow(clippy::unnecessary_cast)]
    fn open_at(
        parent: &File,
        name: &CStr,
        flags: i32,
        mode: libc::mode_t,
    ) -> std::io::Result<File> {
        // O_NONBLOCK prevents a malicious FIFO from hanging validation before
        // fstat rejects it. O_NOFOLLOW applies to every component we open.
        // SAFETY: valid descriptor, NUL-terminated name, no retained pointers;
        // successful openat transfers a fresh owned descriptor to File.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                mode as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: fd is a newly created, uniquely owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn open_path(path: &Path, directory: bool) -> Result<File> {
        ensure!(
            path.is_absolute(),
            "scratch allocation requires absolute paths"
        );
        let mut current = File::open("/")?;
        let parts: Vec<_> = path.components().collect();
        for (index, component) in parts.iter().enumerate() {
            let name = match component {
                Component::RootDir | Component::CurDir => continue,
                Component::ParentDir => anyhow::bail!("scratch path must not contain '..'"),
                Component::Normal(name) => CString::new(name.as_bytes())?,
                _ => anyhow::bail!("unsupported scratch path component"),
            };
            let dir = directory || index + 1 != parts.len();
            current = open_at(
                &current,
                &name,
                libc::O_RDONLY | if dir { libc::O_DIRECTORY } else { 0 },
                0,
            )
            .with_context(|| format!("open scratch path without symlinks: {}", path.display()))?;
        }
        Ok(current)
    }
}

#[cfg(all(test, unix))]
mod tests;
