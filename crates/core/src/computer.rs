//! Execution targets. Implementations live at the edge; tool semantics stay shared.
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;

pub struct ExecRequest {
    pub command: String,
    pub cwd: std::path::PathBuf,
    pub timeout: Duration,
}

pub struct ExecOutput {
    pub output: Vec<u8>,
    pub exit_code: u32,
    /// Whether this is the shell's own exit code, not a transport or launcher
    /// status (including a signal mapped to an exit code).
    pub shell_exited: bool,
    pub truncated: bool,
}

/// Result of a windowed read: either raw bytes (for images or fallback targets)
/// or an already-bounded UTF-8 slice with complete-file line/byte metadata.
pub enum ReadOutcome {
    Bytes(Vec<u8>),
    Window {
        text: String,
        file_bytes: usize,
        total_lines: usize,
        start_line: usize,
        start_byte: usize,
        end_byte: usize,
        selected_end_byte: usize,
        truncated: bool,
    },
}

#[async_trait]
pub trait Computer: Send + Sync {
    /// An absent file is reported as an `io::Error` with kind `NotFound`.
    async fn read(&self, path: &Path) -> Result<Vec<u8>>;
    /// Check for an entry at a creation destination, without following a final symlink.
    /// The default is for adapters without symlinks; filesystem adapters must
    /// override it.
    async fn entry_exists(&self, path: &Path) -> Result<bool> {
        match self.read(path).await {
            Ok(_) => Ok(true),
            Err(e) if is_not_found(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
    async fn read_window(
        &self,
        path: &Path,
        offset: Option<usize>,
        limit: Option<usize>,
        max_bytes: usize,
        max_image_bytes: usize,
    ) -> Result<ReadOutcome> {
        let _ = (offset, limit, max_bytes, max_image_bytes);
        Ok(ReadOutcome::Bytes(self.read(path).await?))
    }
    async fn write(&self, path: &Path, bytes: &[u8]) -> Result<()>;
    /// Create a new file exclusively when supported by the target. Otherwise
    /// recheck its absence before writing, which is not safe against a
    /// concurrent creator.
    async fn write_new(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        if self.entry_exists(path).await? {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
        }
        self.write(path, bytes).await
    }
    async fn create_dir_all(&self, path: &Path) -> Result<()>;
    /// Remove a file. By default through `rm` on the computer's shell.
    async fn remove_file(&self, path: &Path) -> Result<()> {
        let quoted = format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
        let out = self
            .exec(ExecRequest {
                command: format!("rm -- {quoted}"),
                cwd: path.parent().unwrap_or(Path::new("/")).to_path_buf(),
                timeout: Duration::from_secs(30),
            })
            .await?;
        anyhow::ensure!(
            out.exit_code == 0,
            "{}",
            String::from_utf8_lossy(&out.output).trim()
        );
        Ok(())
    }
    /// Dropping the future must revoke the remote command's lifetime lease.
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput>;
}

pub(crate) fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
}

/// Local filesystem adapter. Local bash retains its native elevation/PATH support.
pub struct Local;

#[async_trait]
impl Computer for Local {
    async fn read(&self, path: &Path) -> Result<Vec<u8>> {
        Ok(tokio::fs::read(path).await?)
    }
    async fn entry_exists(&self, path: &Path) -> Result<bool> {
        match tokio::fs::symlink_metadata(path).await {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
    async fn write_new(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        use std::io::Write;
        let path = path.to_path_buf();
        let bytes = bytes.to_vec();
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            finish_new_file(file, &path, &bytes, |file, data| file.write_all(data))
        })
        .await??;
        Ok(())
    }
    async fn read_window(
        &self,
        path: &Path,
        offset: Option<usize>,
        limit: Option<usize>,
        max_bytes: usize,
        max_image_bytes: usize,
    ) -> Result<ReadOutcome> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            read_local_window(&path, offset, limit, max_bytes, max_image_bytes)
        })
        .await?
    }
    async fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let path = path.to_path_buf();
        let bytes = bytes.to_vec();
        tokio::task::spawn_blocking(move || write_local(&path, &bytes)).await??;
        Ok(())
    }
    async fn remove_file(&self, path: &Path) -> Result<()> {
        Ok(tokio::fs::remove_file(path).await?)
    }
    async fn create_dir_all(&self, path: &Path) -> Result<()> {
        Ok(tokio::fs::create_dir_all(path).await?)
    }
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        use anyhow::Context;
        use std::process::Stdio;
        use tokio::io::{AsyncRead, AsyncReadExt};
        async fn capture(mut reader: impl AsyncRead + Unpin) -> std::io::Result<(Vec<u8>, bool)> {
            let mut bytes = Vec::new();
            let mut chunk = [0; 8192];
            let mut truncated = false;
            loop {
                let n = reader.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                let keep = n.min(60_000usize.saturating_sub(bytes.len()));
                bytes.extend_from_slice(&chunk[..keep]);
                truncated |= keep < n;
            }
            Ok((bytes, truncated))
        }
        let mut command = tokio::process::Command::new("bash");
        command
            .args(["-lc", &request.command])
            .current_dir(&request.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::process::isolate(&mut command);
        let mut child = command.spawn()?;
        let group = crate::process::Group::adopt(child.id());
        let stdout = child.stdout.take().context("missing stdout")?;
        let stderr = child.stderr.take().context("missing stderr")?;
        let (status, (mut output, out_cut), (errors, err_cut)) =
            tokio::time::timeout(request.timeout, async {
                tokio::try_join!(child.wait(), capture(stdout), capture(stderr))
            })
            .await
            .context("command timed out")??;
        group.release();
        let keep = errors.len().min(60_000usize.saturating_sub(output.len()));
        output.extend_from_slice(&errors[..keep]);
        Ok(ExecOutput {
            output,
            exit_code: status.code().map(|code| code as u32).unwrap_or(255),
            shell_exited: status.code().is_some(),
            truncated: out_cut || err_cut || keep < errors.len(),
        })
    }
}

fn read_first_chunk(reader: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < 12.min(buf.len()) {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

pub(crate) fn check_image_size(len: u64, max_image_bytes: usize) -> Result<()> {
    if len > max_image_bytes as u64 {
        anyhow::bail!(
            "image is {} bytes; maximum is {} bytes",
            len,
            max_image_bytes
        );
    }
    Ok(())
}

fn read_local_window(
    path: &Path,
    offset: Option<usize>,
    limit: Option<usize>,
    max_bytes: usize,
    max_image_bytes: usize,
) -> Result<ReadOutcome> {
    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
        return Err(std::io::Error::from_raw_os_error(libc::EISDIR).into());
    }
    if !meta.file_type().is_file() {
        anyhow::bail!("not a regular file");
    }

    let file = std::fs::File::open(path)?;
    read_window_from_reader(
        file,
        Some(meta.len()),
        offset,
        limit,
        max_bytes,
        max_image_bytes,
    )
}

pub(crate) fn read_window_from_reader(
    mut reader: impl std::io::Read,
    known_len: Option<u64>,
    offset: Option<usize>,
    limit: Option<usize>,
    max_bytes: usize,
    max_image_bytes: usize,
) -> Result<ReadOutcome> {
    let buf_len = match known_len {
        Some(len) => usize::try_from(len)
            .unwrap_or(64 * 1024)
            .clamp(12, 64 * 1024),
        None => 64 * 1024,
    };
    let mut buf = vec![0u8; buf_len];
    let first_len = read_first_chunk(&mut reader, &mut buf)?;

    if image_media_type(&buf[..first_len]).is_some() {
        if let Some(len) = known_len {
            check_image_size(len, max_image_bytes)?;
        }
        let capacity = known_len
            .and_then(|len| usize::try_from(len).ok())
            .unwrap_or(max_image_bytes)
            .min(max_image_bytes);
        let mut bytes = Vec::with_capacity(capacity.max(first_len));
        bytes.extend_from_slice(&buf[..first_len]);
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    check_image_size((bytes.len() + n) as u64, max_image_bytes)?;
                    bytes.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        return Ok(ReadOutcome::Bytes(bytes));
    }

    let start = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(usize::MAX);
    let mut file_bytes = 0usize;
    let mut total_lines = 0usize;
    let mut start_byte: Option<usize> = None;
    let mut selected_end_byte: Option<usize> = None;
    let mut prev_was_nl = true;
    let mut captured = Vec::new();
    let capture_cap = max_bytes.saturating_add(4);
    let mut utf8 = crate::utf8::Utf8Stream::default();

    let mut chunk_len = first_len;
    loop {
        if chunk_len == 0 {
            break;
        }
        let bytes = &buf[..chunk_len];
        utf8.push_strict(bytes)?;

        let mut cursor = 0usize;
        while cursor < bytes.len() {
            if prev_was_nl {
                total_lines += 1;
                if total_lines == start {
                    start_byte = Some(file_bytes);
                    selected_end_byte = Some(file_bytes);
                }
                prev_was_nl = false;
            }
            let nl = bytes[cursor..].iter().position(|&b| b == b'\n');
            let seg_end = match nl {
                Some(rel) => {
                    prev_was_nl = true;
                    cursor + rel + 1
                }
                None => bytes.len(),
            };
            let seg = &bytes[cursor..seg_end];
            if total_lines >= start && total_lines - start < limit {
                selected_end_byte = Some(file_bytes + seg.len());
                if captured.len() < capture_cap {
                    let take = seg.len().min(capture_cap - captured.len());
                    captured.extend_from_slice(&seg[..take]);
                }
            }
            file_bytes += seg.len();
            cursor = seg_end;
        }

        loop {
            match reader.read(&mut buf) {
                Ok(n) => {
                    chunk_len = n;
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    utf8.finish_strict()?;

    let start_byte = start_byte.unwrap_or(file_bytes);
    let selected_end_byte = selected_end_byte.unwrap_or(file_bytes);
    let mut rel_end = (selected_end_byte - start_byte).min(max_bytes);
    if rel_end < captured.len() {
        while rel_end > 0 && (captured[rel_end] & 0xC0) == 0x80 {
            rel_end -= 1;
        }
        if rel_end > 0
            && start_byte + rel_end < selected_end_byte
            && captured[rel_end - 1] == b'\r'
            && captured[rel_end] == b'\n'
        {
            rel_end -= 1;
        }
    }
    captured.truncate(rel_end);
    let text = String::from_utf8(captured)?;
    let end_byte = start_byte + text.len();
    Ok(ReadOutcome::Window {
        text,
        file_bytes,
        total_lines,
        start_line: start,
        start_byte,
        end_byte,
        selected_end_byte,
        truncated: end_byte < selected_end_byte,
    })
}

pub(crate) fn image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

/// Resolve `path` across up to 40 symlink hops for a write target.
pub fn resolve_write_target(path: &Path) -> std::io::Result<std::path::PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(real) => Ok(real),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut cur = path.to_path_buf();
            for _ in 0..40 {
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        let target = std::fs::read_link(&cur)?;
                        cur = if target.is_absolute() {
                            target
                        } else {
                            cur.parent().unwrap_or_else(|| Path::new("")).join(target)
                        };
                    }
                    _ => return Ok(cur),
                }
            }
            Err(std::io::Error::from_raw_os_error(libc::ELOOP))
        }
        Err(e) => Err(e),
    }
}

fn current_effective_uid() -> u32 {
    // SAFETY: POSIX `geteuid()` takes no arguments and is always safe to call.
    unsafe { libc::geteuid() }
}

/// Atomic replacement is attempted only for single-link files owned by the
/// effective UID, where everything a new inode must carry over (owner, group,
/// mode, ACLs, labels, `user.*` attributes) can be read and compared.
fn can_replace_atomically(meta: &std::fs::Metadata, effective_uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() == 1 && meta.uid() == effective_uid
}

fn is_dir_create_denied(err: &std::io::Error) -> bool {
    if matches!(
        err.raw_os_error(),
        Some(libc::EACCES | libc::EPERM | libc::EROFS)
    ) {
        return true;
    }
    err.kind() == std::io::ErrorKind::PermissionDenied
}

fn is_rename_fallback(err: &std::io::Error) -> bool {
    if matches!(
        err.raw_os_error(),
        Some(libc::EBUSY | libc::EXDEV | libc::EACCES | libc::EPERM | libc::EROFS)
    ) {
        return true;
    }
    err.kind() == std::io::ErrorKind::PermissionDenied
}

fn chown_tmp_gid(file: &std::fs::File, target: &std::fs::Metadata) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    std::os::unix::fs::fchown(file, None, Some(target.gid()))
}

/// What a replacement inode must carry over to stand in for the target: owner,
/// group, mode (with set-id bits) and every extended attribute (POSIX ACLs,
/// security labels, `user.*`), sorted by name.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    uid: u32,
    gid: u32,
    mode: u32,
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

fn identity(file: &std::fs::File) -> std::io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok(Identity {
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.mode() & 0o7777,
        xattrs: xattrs(file)?,
    })
}

/// Fill a variable-length attribute buffer: ask for its size, then read it,
/// again if it grew in between.
fn xattr_buffer(
    mut call: impl FnMut(*mut libc::c_void, usize) -> libc::ssize_t,
) -> std::io::Result<Vec<u8>> {
    loop {
        let len = call(std::ptr::null_mut(), 0);
        if len < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut buf = vec![0u8; len as usize];
        let got = call(buf.as_mut_ptr().cast(), buf.len());
        if got >= 0 {
            buf.truncate(got as usize);
            return Ok(buf);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ERANGE) {
            return Err(err);
        }
    }
}

/// Every extended attribute of `file`, sorted; none where the filesystem has none.
fn xattrs(file: &std::fs::File) -> std::io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    xattrs_with(
        // SAFETY: xattr_buffer passes a pointer and the length of the buffer it points to.
        |buf, len| unsafe { xattr_sys::list(fd, buf.cast(), len) },
        // SAFETY: as above, with a NUL-terminated name.
        |name, buf, len| unsafe { xattr_sys::get(fd, name.as_ptr(), buf, len) },
    )
}

/// The descriptor-based xattr calls. macOS takes an extra options argument
/// (and a position for values), always 0 here.
mod xattr_sys;

/// `xattrs` over its two syscalls: list the names, then read each value.
fn xattrs_with(
    list: impl FnMut(*mut libc::c_void, usize) -> libc::ssize_t,
    mut get: impl FnMut(&std::ffi::CStr, *mut libc::c_void, usize) -> libc::ssize_t,
) -> std::io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let names = match xattr_buffer(list) {
        Ok(names) => names,
        Err(e) if e.raw_os_error() == Some(libc::ENOTSUP) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for name in names.split(|&b| b == 0).filter(|name| !name.is_empty()) {
        let cname = std::ffi::CString::new(name)?;
        let value = xattr_buffer(|buf, len| get(&cname, buf, len))?;
        out.push((name.to_vec(), value));
    }
    out.sort();
    Ok(out)
}

/// Give `file` exactly the attributes in `want`.
fn copy_xattrs(want: &[(Vec<u8>, Vec<u8>)], file: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    let have = xattrs(file)?;
    for (name, _) in &have {
        if !want.iter().any(|(wanted, _)| wanted == name) {
            let cname = std::ffi::CString::new(name.as_slice())?;
            // SAFETY: a valid descriptor and a NUL-terminated name.
            if unsafe { xattr_sys::remove(fd, cname.as_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    for (name, value) in want {
        if have.iter().any(|(n, v)| n == name && v == value) {
            continue;
        }
        let cname = std::ffi::CString::new(name.as_slice())?;
        // SAFETY: a valid descriptor, a NUL-terminated name and `value.len()` bytes.
        let set = unsafe { xattr_sys::set(fd, cname.as_ptr(), value.as_ptr().cast(), value.len()) };
        if set != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Give the temp file the target's attributes, and report what it ended up with.
fn carry_attributes(want: &Identity, tmp: &std::fs::File) -> std::io::Result<Identity> {
    copy_xattrs(&want.xattrs, tmp)?;
    identity(tmp)
}

/// Write `bytes` to `path` (following symlinks).
///
/// New files are written with `create_new` and removed on error. Existing
/// single-link files owned by the current effective UID are replaced
/// atomically via a synced temporary file in the parent directory that carries
/// the target's group, mode and extended attributes (POSIX ACLs, security
/// labels, `user.*`). When that identity cannot be reproduced or replacement is
/// refused (hard links, foreign owner, a group, mode or attribute the temp file
/// cannot take, `EACCES`/`EPERM`/`EROFS` on temp creation, or
/// `EBUSY`/`EXDEV`/dir refusals on `persist`), this falls back to a non-atomic
/// in-place overwrite (`set_len(0)`, write, `sync_all`), which can leave a
/// partial file on a mid-write error.
fn write_local(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    write_local_with(
        path,
        bytes,
        current_effective_uid(),
        chown_tmp_gid,
        |file, data| file.write_all(data),
        |tmp, target| tmp.persist(target).map(|_| ()).map_err(|e| e.error),
        identity,
        carry_attributes,
    )
}

fn finish_new_file(
    mut file: std::fs::File,
    path: &Path,
    bytes: &[u8],
    write_bytes: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Err(err) = write_bytes(&mut file, bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_local_with<C, F, P, T, K>(
    path: &Path,
    bytes: &[u8],
    effective_uid: u32,
    chown_gid: C,
    mut write_bytes: F,
    persist_tmp: P,
    identify_target: T,
    carry: K,
) -> std::io::Result<()>
where
    C: FnOnce(&std::fs::File, &std::fs::Metadata) -> std::io::Result<()>,
    F: FnMut(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
    P: FnOnce(tempfile::NamedTempFile, &Path) -> std::io::Result<()>,
    T: FnOnce(&std::fs::File) -> std::io::Result<Identity>,
    K: FnOnce(&Identity, &std::fs::File) -> std::io::Result<Identity>,
{
    let target = resolve_write_target(path)?;

    match std::fs::symlink_metadata(&target) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
            {
                Ok(file) => return finish_new_file(file, &target, bytes, &mut write_bytes),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
        Ok(_) => {}
    }

    let meta = std::fs::symlink_metadata(&target)?;
    if meta.is_dir() {
        return Err(std::io::Error::from_raw_os_error(libc::EISDIR));
    }
    if !meta.file_type().is_file() {
        return std::fs::write(&target, bytes);
    }

    // Verify OS write permission (e.g. 0o444, immutable, read-only fs) without truncating,
    // and keep the handle open so a refused rename can still overwrite in place.
    let mut existing = std::fs::OpenOptions::new().write(true).open(&target)?;

    let want = if can_replace_atomically(&meta, effective_uid) {
        identify_target(&existing).ok()
    } else {
        None
    };
    if let Some(want) = want {
        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        match tempfile::Builder::new()
            .prefix(".bruh-write-")
            .tempfile_in(parent)
        {
            Ok(mut tmp) => {
                if chown_gid(tmp.as_file(), &meta).is_ok() {
                    write_bytes(tmp.as_file_mut(), bytes)?;
                    // Apply mode after writing (and after fchown) so neither clears
                    // S_ISUID / S_ISGID, then carry the attributes over: an ACL sets
                    // the group bits to its mask, as on the target. Replace only a
                    // temp that ended up identical, inherited defaults removed.
                    tmp.as_file().set_permissions(meta.permissions())?;
                    if carry(&want, tmp.as_file()).is_ok_and(|got| got == want) {
                        tmp.as_file().sync_all()?;
                        match persist_tmp(tmp, &target) {
                            Ok(()) => return Ok(()),
                            Err(e) if is_rename_fallback(&e) => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
            Err(e) if is_dir_create_denied(&e) => {}
            Err(e) => return Err(e),
        }
    }

    // Fall back to an in-place overwrite when the parent refuses temp files,
    // rename onto the target fails (e.g. bind-mounted EBUSY), replacing would
    // break hard links or ownership, the temp file cannot carry the target's
    // group, mode or extended attributes.
    existing.set_len(0)?;
    write_bytes(&mut existing, bytes)?;
    existing.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The production write and rename, for tests that vary only other seams.
    fn write_all(file: &mut std::fs::File, data: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        file.write_all(data)
    }
    fn persist(tmp: tempfile::NamedTempFile, target: &Path) -> std::io::Result<()> {
        tmp.persist(target).map(|_| ()).map_err(|e| e.error)
    }

    #[tokio::test]
    async fn local_write_atomically_replaces_and_leaves_target_intact_on_error() {
        use std::io::Write;
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        // New files take the directory's group where BSD semantics apply
        // (macOS's /private/tmp is wheel's), and only a member of a file's
        // group may set its setgid bit. Ours makes the bits below settable.
        std::os::unix::fs::chown(dir.path(), None, Some(unsafe { libc::getegid() })).unwrap();
        let real = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&real, "original").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let ino_before = std::fs::metadata(&real).unwrap().ino();
        symlink(&real, &link).unwrap();

        Local.write(&link, b"updated").await.unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "updated");
        let after = std::fs::metadata(&real).unwrap();
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
        assert_ne!(after.ino(), ino_before, "atomic rename must replace inode");

        // Failure after creating the temp file leaves the target byte-identical with no temp left.
        let err = write_local_with(
            &real,
            b"corrupted",
            current_effective_uid(),
            chown_tmp_gid,
            |file, data| {
                file.write_all(&data[..4])?;
                Err(std::io::Error::other("injected disk full"))
            },
            persist,
            identity,
            carry_attributes,
        )
        .unwrap_err();
        assert!(err.to_string().contains("injected disk full"), "{err}");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "updated");
        assert_eq!(std::fs::metadata(&real).unwrap().ino(), after.ino());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".bruh-write-"))
            .collect();
        assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");

        // Read-only file must refuse without overwriting via directory rename.
        let ro = dir.path().join("readonly.txt");
        std::fs::write(&ro, "keep-me").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(Local.write(&ro, b"clobber").await.is_err());
        assert_eq!(std::fs::read_to_string(&ro).unwrap(), "keep-me");

        // Setuid and setgid bits survive atomic replacement.
        for mode in [0o4755, 0o2755, 0o6755] {
            let suid = dir.path().join(format!("special_{mode:o}"));
            std::fs::write(&suid, "before").unwrap();
            std::fs::set_permissions(&suid, std::fs::Permissions::from_mode(mode)).unwrap();
            let suid_ino = std::fs::metadata(&suid).unwrap().ino();
            Local.write(&suid, b"after").await.unwrap();
            let suid_after = std::fs::metadata(&suid).unwrap();
            assert_ne!(suid_after.ino(), suid_ino);
            assert_eq!(
                suid_after.permissions().mode() & 0o7777,
                mode,
                "mode {mode:#o} lost special bits"
            );
            assert_eq!(std::fs::read_to_string(&suid).unwrap(), "after");
        }
    }

    #[tokio::test]
    async fn local_write_falls_back_in_place_for_readonly_dir_and_hard_links() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();

        // Writable file inside a 0555 directory succeeds in place and keeps its inode.
        let locked_dir = dir.path().join("locked");
        std::fs::create_dir(&locked_dir).unwrap();
        let target = locked_dir.join("file.txt");
        std::fs::write(&target, "before").unwrap();
        let target_ino = std::fs::metadata(&target).unwrap().ino();
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let write_res = Local.write(&target, b"after").await;
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_res.unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");
        assert_eq!(std::fs::metadata(&target).unwrap().ino(), target_ino);

        // Hard-linked file updates in place so all links share the new content.
        let link_a = dir.path().join("a.txt");
        let link_b = dir.path().join("b.txt");
        std::fs::write(&link_a, "old").unwrap();
        std::fs::hard_link(&link_a, &link_b).unwrap();
        let shared_ino = std::fs::metadata(&link_a).unwrap().ino();
        Local.write(&link_a, b"new-shared").await.unwrap();
        assert_eq!(std::fs::read_to_string(&link_a).unwrap(), "new-shared");
        assert_eq!(std::fs::read_to_string(&link_b).unwrap(), "new-shared");
        assert_eq!(std::fs::metadata(&link_a).unwrap().ino(), shared_ino);
        assert_eq!(std::fs::metadata(&link_b).unwrap().ino(), shared_ino);

        // Mid-write failure on the in-place fallback leaves the target truncated/partial.
        let err = write_local_with(
            &link_a,
            b"corrupted",
            current_effective_uid(),
            chown_tmp_gid,
            |file, data| {
                use std::io::Write;
                file.write_all(&data[..4])?;
                Err(std::io::Error::other("injected fallback io error"))
            },
            |_, _| panic!("hard-linked file must not enter atomic persist"),
            identity,
            carry_attributes,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("injected fallback io error"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&link_a).unwrap(), "corr");
        assert_eq!(std::fs::read_to_string(&link_b).unwrap(), "corr");
        assert_eq!(std::fs::metadata(&link_a).unwrap().ino(), shared_ino);

        // Foreign-owned file (uid != effective_uid) falls back in place and keeps its inode.
        let foreign = dir.path().join("foreign.txt");
        std::fs::write(&foreign, "owned-by-other").unwrap();
        let foreign_ino = std::fs::metadata(&foreign).unwrap().ino();
        let other_uid = current_effective_uid().wrapping_add(1);
        write_local_with(
            &foreign,
            b"updated-foreign",
            other_uid,
            chown_tmp_gid,
            write_all,
            |_, _| panic!("foreign-owned file must not enter atomic persist"),
            identity,
            carry_attributes,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&foreign).unwrap(),
            "updated-foreign"
        );
        assert_eq!(std::fs::metadata(&foreign).unwrap().ino(), foreign_ino);

        // Refused rename (e.g. bind mount returning EBUSY) drops the temp file and falls back in place.
        let bound = dir.path().join("bound.txt");
        std::fs::write(&bound, "mounted").unwrap();
        let bound_ino = std::fs::metadata(&bound).unwrap().ino();
        let mut persist_called = false;
        write_local_with(
            &bound,
            b"rewritten-in-place",
            current_effective_uid(),
            chown_tmp_gid,
            write_all,
            |tmp, _| {
                persist_called = true;
                drop(tmp);
                Err(std::io::Error::from_raw_os_error(libc::EBUSY))
            },
            identity,
            carry_attributes,
        )
        .unwrap();
        assert!(persist_called);
        assert_eq!(
            std::fs::read_to_string(&bound).unwrap(),
            "rewritten-in-place"
        );
        assert_eq!(std::fs::metadata(&bound).unwrap().ino(), bound_ino);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".bruh-write-"))
            .collect();
        assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");

        // Non-fallback persist errors still fail without overwriting existing contents.
        let persist_err = write_local_with(
            &bound,
            b"should-not-overwrite",
            current_effective_uid(),
            chown_tmp_gid,
            write_all,
            |tmp, _| {
                drop(tmp);
                Err(std::io::Error::from_raw_os_error(libc::EIO))
            },
            identity,
            carry_attributes,
        )
        .unwrap_err();
        assert_eq!(persist_err.raw_os_error(), Some(libc::EIO));
        assert_eq!(
            std::fs::read_to_string(&bound).unwrap(),
            "rewritten-in-place"
        );
        assert_eq!(std::fs::metadata(&bound).unwrap().ino(), bound_ino);

        // Uncopyable group (fchown EPERM) drops the temp file and falls back in place.
        let unowned_grp = dir.path().join("nonmember_group.txt");
        std::fs::write(&unowned_grp, "before-group").unwrap();
        let unowned_grp_ino = std::fs::metadata(&unowned_grp).unwrap().ino();
        write_local_with(
            &unowned_grp,
            b"after-group",
            current_effective_uid(),
            |_, _| Err(std::io::Error::from_raw_os_error(libc::EPERM)),
            write_all,
            |_, _| panic!("EPERM fchown must fall back in place instead of persisting"),
            identity,
            carry_attributes,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&unowned_grp).unwrap(),
            "after-group"
        );
        assert_eq!(
            std::fs::metadata(&unowned_grp).unwrap().ino(),
            unowned_grp_ino
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".bruh-write-"))
            .collect();
        assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");

        // A temp file whose group, mode or attributes differ from the target's
        // after all copying is discarded, and the target is written in place.
        for (what, change) in [
            (
                "mode",
                (|got: &mut Identity| got.mode ^= 0o2000) as fn(&mut Identity),
            ),
            ("group", |got: &mut Identity| {
                got.gid = got.gid.wrapping_add(1)
            }),
            ("attribute", |got: &mut Identity| {
                got.xattrs.push((b"user.extra".to_vec(), b"1".to_vec()))
            }),
        ] {
            let target = dir.path().join(format!("mismatch_{what}.txt"));
            std::fs::write(&target, "before").unwrap();
            let ino = std::fs::metadata(&target).unwrap().ino();
            write_local_with(
                &target,
                b"after",
                current_effective_uid(),
                chown_tmp_gid,
                write_all,
                |_, _| panic!("a temp file with a different {what} must not replace the target"),
                identity,
                |want, tmp| {
                    let mut got = carry_attributes(want, tmp)?;
                    change(&mut got);
                    Ok(got)
                },
            )
            .unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "after", "{what}");
            assert_eq!(std::fs::metadata(&target).unwrap().ino(), ino, "{what}");
        }

        // An attribute the temp file cannot take, or a target whose identity
        // cannot be read, also leaves the replacement alone.
        let uncopyable = dir.path().join("uncopyable.txt");
        std::fs::write(&uncopyable, "before").unwrap();
        let ino = std::fs::metadata(&uncopyable).unwrap().ino();
        write_local_with(
            &uncopyable,
            b"after",
            current_effective_uid(),
            chown_tmp_gid,
            write_all,
            |_, _| panic!("a temp file missing an attribute must not replace the target"),
            identity,
            |_, _| Err(std::io::Error::from_raw_os_error(libc::EPERM)),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&uncopyable).unwrap(), "after");
        assert_eq!(std::fs::metadata(&uncopyable).unwrap().ino(), ino);
        let unreadable = dir.path().join("unreadable.txt");
        std::fs::write(&unreadable, "before").unwrap();
        let ino = std::fs::metadata(&unreadable).unwrap().ino();
        write_local_with(
            &unreadable,
            b"after",
            current_effective_uid(),
            |_, _| panic!("no temp file is made for a target whose identity is unknown"),
            write_all,
            |_, _| panic!("a target whose identity is unknown must not be replaced"),
            |_| Err(std::io::Error::from_raw_os_error(libc::EIO)),
            |_, _| panic!("nothing to carry without the target's identity"),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&unreadable).unwrap(), "after");
        assert_eq!(std::fs::metadata(&unreadable).unwrap().ino(), ino);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".bruh-write-"))
            .collect();
        assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");
    }

    /// Sets the extended attribute `name` (`user.*`, or a `system.*` ACL) to
    /// `value`; false when the filesystem does not support it.
    fn set_xattr(file: &std::fs::File, name: &std::ffi::CStr, value: &[u8]) -> bool {
        use std::os::fd::AsRawFd;
        // SAFETY: a valid descriptor, a NUL-terminated name and `value.len()` bytes.
        unsafe {
            xattr_sys::set(
                file.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
            ) == 0
        }
    }

    #[tokio::test]
    async fn local_write_carries_extended_attributes_to_the_replacement() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let tagged = dir.path().join("tagged.txt");
        std::fs::write(&tagged, "before").unwrap();
        if !set_xattr(
            &std::fs::File::open(&tagged).unwrap(),
            c"user.bruh-test",
            b"kept",
        ) {
            eprintln!("skipped: no user extended attributes on this filesystem");
            return;
        }
        let before = identity(&std::fs::File::open(&tagged).unwrap()).unwrap();
        let ino = std::fs::metadata(&tagged).unwrap().ino();
        Local.write(&tagged, b"after").await.unwrap();
        assert_eq!(std::fs::read_to_string(&tagged).unwrap(), "after");
        assert_ne!(
            std::fs::metadata(&tagged).unwrap().ino(),
            ino,
            "still replaced atomically"
        );
        assert_eq!(
            identity(&std::fs::File::open(&tagged).unwrap()).unwrap(),
            before,
            "attribute lost"
        );

        // A temp file that picked up attributes the target lacks (a default ACL,
        // a label) is cleaned before it replaces the target.
        let plain = dir.path().join("plain.txt");
        std::fs::write(&plain, "before").unwrap();
        let before = identity(&std::fs::File::open(&plain).unwrap()).unwrap();
        let ino = std::fs::metadata(&plain).unwrap().ino();
        write_local_with(
            &plain,
            b"after",
            current_effective_uid(),
            |tmp, target| {
                assert!(set_xattr(tmp, c"user.inherited", b"1"));
                chown_tmp_gid(tmp, target)
            },
            write_all,
            persist,
            identity,
            carry_attributes,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&plain).unwrap(), "after");
        assert_ne!(std::fs::metadata(&plain).unwrap().ino(), ino);
        assert_eq!(
            identity(&std::fs::File::open(&plain).unwrap()).unwrap(),
            before
        );
    }

    /// POSIX ACLs stored as `system.posix_acl_*` attributes are Linux's; macOS
    /// has neither those names nor directory default ACLs that act on them.
    #[cfg(target_os = "linux")]
    mod posix_acl {
        use super::*;

        /// Read one attribute directly (not through `xattrs`); None when absent.
        fn get_xattr(path: &Path, name: &std::ffi::CStr) -> Option<Vec<u8>> {
            use std::os::fd::AsRawFd;
            let file = std::fs::File::open(path).unwrap();
            let mut buf = vec![0u8; 4096];
            // SAFETY: a valid descriptor, a NUL-terminated name and a 4096-byte buffer.
            let len = unsafe {
                xattr_sys::get(
                    file.as_raw_fd(),
                    name.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            (len >= 0).then(|| {
                buf.truncate(len as usize);
                buf
            })
        }

        /// A POSIX ACL in the kernel's xattr form: version 2, then (tag, perm, id) entries.
        fn posix_acl(entries: &[(u16, u16, u32)]) -> Vec<u8> {
            let mut acl = 2u32.to_le_bytes().to_vec();
            for (tag, perm, id) in entries {
                acl.extend(tag.to_le_bytes());
                acl.extend(perm.to_le_bytes());
                acl.extend(id.to_le_bytes());
            }
            acl
        }

        #[tokio::test]
        async fn local_write_keeps_a_real_acl_and_drops_an_inherited_one() {
            use std::os::unix::fs::MetadataExt;
            const ANY: u32 = u32::MAX;
            // user::rw-, user:nobody:rw-, group::r--, mask::rw-, other::---
            let acl = posix_acl(&[
                (0x01, 6, ANY),
                (0x02, 6, 65534),
                (0x04, 4, ANY),
                (0x10, 6, ANY),
                (0x20, 0, ANY),
            ]);

            let dir = tempfile::tempdir().unwrap();
            let shared = dir.path().join("shared.txt");
            std::fs::write(&shared, "before").unwrap();
            if !set_xattr(
                &std::fs::File::open(&shared).unwrap(),
                c"system.posix_acl_access",
                &acl,
            ) {
                eprintln!("skipped: no POSIX ACLs on this filesystem");
                return;
            }
            let before = identity(&std::fs::File::open(&shared).unwrap()).unwrap();
            let ino = std::fs::metadata(&shared).unwrap().ino();
            Local.write(&shared, b"after").await.unwrap();
            assert_eq!(std::fs::read_to_string(&shared).unwrap(), "after");
            assert_ne!(
                std::fs::metadata(&shared).unwrap().ino(),
                ino,
                "the ACL was carried, not kept in place"
            );
            assert_eq!(
                identity(&std::fs::File::open(&shared).unwrap()).unwrap(),
                before,
                "ACL or its mask changed"
            );
            assert_eq!(
                get_xattr(&shared, c"system.posix_acl_access").as_deref(),
                Some(acl.as_slice()),
                "ACL itself"
            );

            // A directory default ACL gives the temp file an access ACL the target
            // never had; the replacement must not carry it.
            let inheriting = dir.path().join("inheriting");
            std::fs::create_dir(&inheriting).unwrap();
            let plain = inheriting.join("plain.txt");
            std::fs::write(&plain, "before").unwrap();
            let before = identity(&std::fs::File::open(&plain).unwrap()).unwrap();
            let ino = std::fs::metadata(&plain).unwrap().ino();
            assert!(set_xattr(
                &std::fs::File::open(&inheriting).unwrap(),
                c"system.posix_acl_default",
                &acl
            ));
            Local.write(&plain, b"after").await.unwrap();
            assert_eq!(std::fs::read_to_string(&plain).unwrap(), "after");
            assert_ne!(
                std::fs::metadata(&plain).unwrap().ino(),
                ino,
                "still replaced atomically"
            );
            assert_eq!(
                identity(&std::fs::File::open(&plain).unwrap()).unwrap(),
                before,
                "inherited ACL kept"
            );
            assert_eq!(
                get_xattr(&plain, c"system.posix_acl_access"),
                None,
                "inherited ACL kept"
            );
        }
    }

    #[test]
    fn attribute_listing_retries_a_grown_buffer_and_treats_unsupported_as_none() {
        fn fail(errno: i32) -> libc::ssize_t {
            xattr_sys::set_errno(errno);
            -1
        }
        // The list grows between the size query and the read: ERANGE, then retry.
        let mut sizes = [3usize, 7].into_iter();
        let mut size = 0;
        let names = xattr_buffer(|buf, len| {
            if buf.is_null() {
                size = sizes.next().unwrap();
                return size as libc::ssize_t;
            }
            if len < 7 {
                return fail(libc::ERANGE);
            }
            // SAFETY: the buffer holds len >= 7 bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(c"user.a".as_ptr().cast::<u8>(), buf.cast::<u8>(), 7)
            };
            7
        })
        .unwrap();
        assert_eq!(names, b"user.a\0");
        assert_eq!(size, 7, "retried with the grown size");
        // A filesystem without attributes has none rather than failing the write.
        assert_eq!(
            xattrs_with(|_, _| fail(libc::ENOTSUP), |_, _, _| unreachable!()).unwrap(),
            Vec::<(Vec<u8>, Vec<u8>)>::new()
        );
        assert_eq!(
            xattrs_with(|_, _| fail(libc::EIO), |_, _, _| unreachable!())
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EIO)
        );
    }

    #[test]
    fn local_write_removes_new_file_on_write_error() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("brand_new.txt");
        assert!(!target.exists());

        let err = write_local_with(
            &target,
            b"partial-new-file",
            current_effective_uid(),
            chown_tmp_gid,
            |file, data| {
                file.write_all(&data[..4])?;
                Err(std::io::Error::other("injected new-file write error"))
            },
            |_, _| panic!("new file must not enter atomic persist"),
            identity,
            carry_attributes,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("injected new-file write error"),
            "{err}"
        );
        assert_eq!(
            std::fs::symlink_metadata(&target).unwrap_err().kind(),
            std::io::ErrorKind::NotFound,
            "failed new-file write must remove partial target"
        );
    }
}
