//! Privileged, host-side Btrfs storage (profile `btrfs-snapshot-v1`). No command
//! is run through a shell.
//!
//! A working set is a writable snapshot of an image's read-only base subvolume;
//! the sandbox's root is its `bundle/rootfs`, handed to runsc in place. A
//! checkpoint is a read-only snapshot of a working set, a clone a writable
//! snapshot of a checkpoint. The host catalog owns references and must stop
//! (or, for a live snapshot, freeze) the runtime before `checkpoint`. This
//! module additionally checks Btrfs UUIDs, read-only state, nested subvolumes
//! and the kernel mount table. One service holds an exclusive storage lock,
//! and operations on its clones are serialized. Failed operations retain their
//! staging objects for explicit recovery, not blind GC.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use uuid::Uuid;

/// A working set is a writable Btrfs snapshot of an image's base subvolume and
/// runsc's rootfs is its `bundle/rootfs`, used in place: one subvolume, so
/// inode numbers are unique (RFC 0025's amendment; the former OverlayFS
/// composition, `btrfs-overlay-v1`, gave base and user files the same
/// (st_dev, st_ino) across subvolumes, which gVisor's gofer conflated).
pub const FILESYSTEM_PROFILE: &str = "btrfs-snapshot-v1";
const PROFILE_VERSION: u32 = 2;
/// The guest's root inside a base or working set.
const ROOTFS: &str = "bundle/rootfs";
/// Service metadata at a working set's subvolume root, beside (never inside)
/// the rootfs; checkpoints and clones inherit it.
const MARKER: &str = ".bruh-storage.json";
const STAGING_SWEEP_MARGIN: Duration = Duration::from_secs(1);
const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
const BTRFS_MAGIC: libc::c_long = 0x9123_683e;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkingSet {
    pub id: String,
    /// Local Btrfs UUID, not a received UUID or a logical catalog identity.
    pub uuid: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub id: String,
    pub uuid: String,
    pub filesystem_profile: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProfile {
    version: u32,
    filesystem_profile: String,
}

struct Inner {
    root: PathBuf,
    _lock: File,
    operations: Mutex<()>,
    /// Checkpoints that passed full validation, by ID: their UUID and the
    /// subvolume stamp seen then. A matching read-only stamp skips re-reading
    /// immutable content; anything else falls back to full validation.
    verified: std::sync::Mutex<HashMap<String, (String, SubvolStamp)>>,
    /// Wall-clock time this handle was created; staging objects created
    /// earlier belong to a previous service process.
    started: Duration,
}

#[derive(Clone)]
pub struct Storage {
    inner: Arc<Inner>,
}

impl Storage {
    /// `root` must be an absolute, root-owned, non-symlink private directory on
    /// the configured Btrfs pool. Missing directories are created with mode 0700;
    /// existing writable/untrusted ancestors are rejected rather than repaired.
    pub fn new(root: PathBuf) -> Result<Self> {
        ensure_root(&root)?;
        for name in ["working", "checkpoints", "staging", "managed"] {
            ensure_private_dir(&root.join(name))?;
        }
        let lock = acquire_lock(&root.join(".storage.lock"))?;
        Ok(Self {
            inner: Arc::new(Inner {
                root,
                _lock: lock,
                operations: Mutex::new(()),
                verified: std::sync::Mutex::new(HashMap::new()),
                started: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .context("system clock before 1970")?,
            }),
        })
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    pub fn working_path(&self, working: &WorkingSet) -> Result<PathBuf> {
        validate_id(&working.id)?;
        validate_uuid(&working.uuid)?;
        Ok(self.root().join("working").join(&working.id))
    }

    pub fn checkpoint_path(&self, checkpoint: &Checkpoint) -> Result<PathBuf> {
        validate_id(&checkpoint.id)?;
        validate_uuid(&checkpoint.uuid)?;
        ensure!(
            checkpoint.filesystem_profile == FILESYSTEM_PROFILE,
            "checkpoint {} uses filesystem profile {:?}; this host supports only {FILESYSTEM_PROFILE} \
             and does not migrate older ones (delete it)",
            checkpoint.id,
            checkpoint.filesystem_profile
        );
        Ok(self.root().join("checkpoints").join(&checkpoint.id))
    }

    /// The sandbox's root filesystem inside a validated working set: runsc's
    /// rootfs, used in place (no mount).
    pub async fn rootfs(&self, working: &WorkingSet) -> Result<PathBuf> {
        let _guard = self.inner.operations.lock().await;
        let path = self.validate_working(working)?;
        Ok(path.join(ROOTFS))
    }

    /// Logical length of an existing Firecracker root disk. This only inspects
    /// metadata; it never creates, grows, or converts a disk image.
    pub async fn working_disk_bytes(&self, working: &WorkingSet) -> Result<u64> {
        let _guard = self.inner.operations.lock().await;
        let path = self.validate_working(working)?;
        disk_image_bytes(&path.join(ROOTFS).with_file_name(crate::firecracker::DISK))
    }

    /// Logical length of the existing root disk captured by a checkpoint.
    /// Missing or malformed images fail closed rather than using a default.
    pub async fn checkpoint_disk_bytes(&self, checkpoint: &Checkpoint) -> Result<u64> {
        let _guard = self.inner.operations.lock().await;
        let path = self.validate_checkpoint(checkpoint)?;
        disk_image_bytes(&path.join(ROOTFS).with_file_name(crate::firecracker::DISK))
    }

    /// Actually probes the profile on the configured pool: a writable snapshot
    /// of a read-only subvolume must not change it. A privileged host check,
    /// not part of the ordinary offline test suite.
    pub async fn check(&self) -> Result<()> {
        require_root()?;
        ensure_btrfs(self.root())?;
        let id = format!("probe-{}", Uuid::new_v4());
        let base = self.root().join("managed").join(&id);
        btrfs_create(&base).await?;
        let mut working = None;
        let result = async {
            fs::create_dir_all(base.join(ROOTFS))?;
            fs::write(base.join(ROOTFS).join("profile-probe"), b"immutable base\n")?;
            btrfs_set_readonly(&base).await?;
            let uuid = btrfs_uuid(&base)?;
            let created = self.create_working(&id, &base, &uuid).await?;
            let rootfs = self.rootfs(working.insert(created)).await?;
            fs::write(rootfs.join("profile-probe"), b"working\n")
                .context("write to a working set")?;
            let unchanged = fs::read(base.join(ROOTFS).join("profile-probe"))?;
            ensure!(
                unchanged == b"immutable base\n",
                "a working set changed its base"
            );
            Ok(())
        }
        .await;
        // Clean up on every path; a cleanup failure never hides the probe's.
        let mut cleanup = Vec::new();
        if let Some(working) = &working
            && let Err(error) = self.delete_working(working).await
        {
            cleanup.push(format!("delete probe working set: {error:#}"));
        }
        if let Err(error) = btrfs_delete(&base, None).await {
            cleanup.push(format!("delete probe base: {error:#}"));
        }
        match (result, cleanup.is_empty()) {
            (Ok(()), true) => Ok(()),
            (Ok(()), false) => bail!(
                "filesystem profile probe {id} cleanup: {}",
                cleanup.join("; ")
            ),
            (Err(error), true) => Err(error.context(format!("filesystem profile probe {id}"))),
            (Err(error), false) => Err(error.context(format!(
                "filesystem profile probe {id} (cleanup also failed: {})",
                cleanup.join("; ")
            ))),
        }
    }

    /// A writable snapshot of a read-only base subvolume (an image's
    /// materialized base: `bundle/rootfs` plus metadata the guest never sees).
    /// The base must be a read-only subvolume below this service root, with the
    /// given UUID and no nested subvolumes.
    ///
    /// Not durable on return, deliberately: forcing a fresh subvolume to disk
    /// costs a full transaction commit. A power loss before the next commit
    /// (≤30 s) leaves the ID absent, unpublished in `staging/`, or published;
    /// `discover_working` and `delete_working` still identify and remove it.
    /// The guest's own writes to a running working set are no more durable.
    pub async fn create_working(
        &self,
        id: &str,
        base: &Path,
        base_uuid: &str,
    ) -> Result<WorkingSet> {
        let _guard = self.inner.operations.lock().await;
        self.prepare()?;
        validate_id(id)?;
        validate_uuid(base_uuid)?;
        validate_absolute(base)?;
        ensure!(
            base.starts_with(self.root()) && !base.starts_with(self.root().join("working")),
            "a base must be an immutable subvolume of this service: {}",
            base.display()
        );
        let directory = open_subvolume(base)?;
        let stamp = subvolume_stamp(&directory)?;
        ensure!(
            stamp.uuid.to_string() == base_uuid,
            "base Btrfs UUID mismatch"
        );
        ensure!(stamp.readonly, "base subvolume is writable");
        ensure_no_nested_fd(&directory)?;
        drop(directory);
        ensure_rootfs(base)?;
        let destination = self.root().join("working").join(id);
        ensure_absent(&destination)?;
        let staging = self.staging("working");
        btrfs_snapshot(base, &staging, false).await?;
        // The subvolume root is never guest-visible; only bundle/rootfs is.
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700))?;
        let marker = staging.join(MARKER);
        if object_exists(&marker)? {
            fs::remove_file(&marker)?;
        }
        write_json_new_unsynced(
            &marker,
            &StoredProfile {
                version: PROFILE_VERSION,
                filesystem_profile: FILESYSTEM_PROFILE.into(),
            },
        )?;
        let uuid = btrfs_uuid(&staging)?;
        rename_noreplace(&staging, &destination)?;
        Ok(WorkingSet {
            id: id.into(),
            uuid,
        })
    }

    /// Revalidates a catalog handle after restart. It does not infer identity
    /// from a pathname, and it never silently replaces a missing working set.
    pub async fn reopen_working(&self, working: &WorkingSet) -> Result<WorkingSet> {
        let _guard = self.inner.operations.lock().await;
        self.validate_working(working)?;
        Ok(working.clone())
    }

    pub async fn reopen_checkpoint(&self, checkpoint: &Checkpoint) -> Result<Checkpoint> {
        let _guard = self.inner.operations.lock().await;
        self.validate_checkpoint(checkpoint)?;
        Ok(checkpoint.clone())
    }

    /// Recover only an ID already reserved by a durable catalog intent. This
    /// handles a crash after publication but before the UUID response was saved;
    /// it is not an inventory scan or authority to adopt arbitrary host objects.
    /// It checks identity (a root-owned, writable subvolume root without nested
    /// subvolumes), not content: every use of the handle revalidates content, and
    /// a crash-truncated working set must remain deletable.
    pub async fn discover_working(&self, id: &str) -> Result<Option<WorkingSet>> {
        let _guard = self.inner.operations.lock().await;
        self.prepare()?;
        validate_id(id)?;
        let path = self.root().join("working").join(id);
        if !object_exists(&path)? {
            return Ok(None);
        }
        let uuid = self.validate_identity(&path, None, false)?.uuid.to_string();
        Ok(Some(WorkingSet {
            id: id.into(),
            uuid,
        }))
    }

    /// As with discover_working, only the catalog may authorize ID discovery.
    pub async fn discover_checkpoint(&self, id: &str) -> Result<Option<Checkpoint>> {
        let _guard = self.inner.operations.lock().await;
        self.prepare()?;
        validate_id(id)?;
        let path = self.root().join("checkpoints").join(id);
        if !object_exists(&path)? {
            return Ok(None);
        }
        validate_owned_directory(&path, true)?;
        let checkpoint = Checkpoint {
            id: id.into(),
            uuid: btrfs_uuid(&path)?,
            filesystem_profile: FILESYSTEM_PROFILE.into(),
        };
        self.validate_checkpoint(&checkpoint)?;
        Ok(Some(checkpoint))
    }

    /// A read-only snapshot of a working set. The caller has stopped its
    /// runtime, or (a live snapshot) frozen it after flushing the guest.
    /// Snapshot creation flushes the source's delalloc and commits the
    /// transaction (including the new directory entry) before returning, so no
    /// separate sync is needed for content or durability. Snapshotting
    /// read-only straight to the destination publishes no writable object
    /// (Btrfs refuses to rename a read-only subvolume anyway); the destination
    /// was checked absent under the operation lock in this root-only directory.
    pub async fn checkpoint(&self, working: &WorkingSet, id: &str) -> Result<Checkpoint> {
        let _guard = self.inner.operations.lock().await;
        let source = self.validate_working(working)?;
        validate_id(id)?;
        let destination = self.root().join("checkpoints").join(id);
        ensure_absent(&destination)?;
        btrfs_snapshot(&source, &destination, true).await?;
        let stamp = stamp_path(&destination)?;
        ensure!(stamp.readonly, "snapshot is not read-only");
        let checkpoint = Checkpoint {
            id: id.into(),
            uuid: stamp.uuid.to_string(),
            filesystem_profile: FILESYSTEM_PROFILE.into(),
        };
        self.validate_checkpoint(&checkpoint)?;
        Ok(checkpoint)
    }

    /// A writable working set from a checkpoint: one snapshot (whose commit is
    /// the cost floor) and a rename. Like create_working it is not separately
    /// synced; after a power loss the clone is absent, unpublished in
    /// `staging/`, or complete. Hosts may call it ahead of need.
    pub async fn clone_checkpoint(&self, source: &Checkpoint, id: &str) -> Result<WorkingSet> {
        let _guard = self.inner.operations.lock().await;
        let source = self.validate_checkpoint(source)?;
        validate_id(id)?;
        let destination = self.root().join("working").join(id);
        ensure_absent(&destination)?;
        let staging = self.staging("clone");
        btrfs_snapshot(&source, &staging, false).await?;
        let stamp = stamp_path(&staging)?;
        ensure!(!stamp.readonly, "clone is not writable");
        rename_noreplace(&staging, &destination)?;
        Ok(WorkingSet {
            id: id.into(),
            uuid: stamp.uuid.to_string(),
        })
    }

    /// Catalog references must have been released first. Deletion is never
    /// recursive over subvolumes, never follows symlinks, and verifies UUID.
    /// An absent working set is already deleted: create/clone are not durable
    /// until the next Btrfs commit, so a power loss can drop a catalogued one.
    /// Content is not revalidated, so a crash-truncated working set is deletable.
    pub async fn delete_working(&self, working: &WorkingSet) -> Result<()> {
        let _guard = self.inner.operations.lock().await;
        self.prepare()?;
        let path = self.working_path(working)?;
        if !object_exists(&path)? {
            return Ok(());
        }
        self.validate_identity(&path, Some(&working.uuid), false)?;
        self.delete_validated(&path, &working.uuid).await
    }

    pub async fn delete_checkpoint(&self, checkpoint: &Checkpoint) -> Result<()> {
        let _guard = self.inner.operations.lock().await;
        let path = self.validate_checkpoint(checkpoint)?;
        self.forget(&checkpoint.id);
        self.delete_validated(&path, &checkpoint.uuid).await
    }

    async fn delete_validated(&self, path: &Path, uuid: &str) -> Result<()> {
        ensure_unmounted(path)?;
        ensure_no_nested_subvolumes(path)?;
        // Deletes by verified subvolume ID, then commits.
        btrfs_delete(path, Some(uuid)).await
    }

    fn prepare(&self) -> Result<()> {
        require_root()?;
        validate_owned_directory(self.root(), true)?;
        ensure_btrfs(self.root())
    }

    /// Root-owned private subvolume root with the expected UUID and writability,
    /// and no nested subvolumes. No content is read.
    fn validate_identity(
        &self,
        path: &Path,
        uuid: Option<&str>,
        readonly: bool,
    ) -> Result<SubvolStamp> {
        validate_owned_directory(path, true)?;
        let directory = open_subvolume(path)?;
        let stamp = subvolume_stamp(&directory)?;
        if let Some(uuid) = uuid {
            ensure!(
                stamp.uuid.to_string() == uuid,
                "storage object Btrfs UUID mismatch"
            );
        }
        ensure!(
            stamp.readonly == readonly,
            "storage subvolume has the wrong read-only state"
        );
        ensure_no_nested_fd(&directory)?;
        Ok(stamp)
    }

    fn validate_working(&self, working: &WorkingSet) -> Result<PathBuf> {
        self.prepare()?;
        let path = self.working_path(working)?;
        validate_owned_directory(&path, true)?;
        let directory = open_subvolume(&path)?;
        let stamp = subvolume_stamp(&directory)?;
        ensure!(
            stamp.uuid.to_string() == working.uuid,
            "working Btrfs UUID mismatch"
        );
        ensure!(!stamp.readonly, "working subvolume is read-only");
        validate_profile(&path)?;
        ensure_no_nested_fd(&directory)?;
        Ok(path)
    }

    fn validate_checkpoint(&self, checkpoint: &Checkpoint) -> Result<PathBuf> {
        self.prepare()?;
        let path = self.checkpoint_path(checkpoint)?;
        validate_owned_directory(&path, true)?;
        let directory = open_subvolume(&path)?;
        let stamp = subvolume_stamp(&directory)?;
        ensure!(
            stamp.uuid.to_string() == checkpoint.uuid,
            "checkpoint Btrfs UUID mismatch"
        );
        ensure!(stamp.readonly, "checkpoint subvolume is writable");
        if self.cached(&checkpoint.id) == Some((checkpoint.uuid.clone(), stamp)) {
            return Ok(path);
        }
        validate_profile(&path)?;
        ensure_no_nested_fd(&directory)?;
        self.inner
            .verified
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(checkpoint.id.clone(), (checkpoint.uuid.clone(), stamp));
        Ok(path)
    }

    fn cached(&self, id: &str) -> Option<(String, SubvolStamp)> {
        self.inner
            .verified
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(id)
            .cloned()
    }

    fn forget(&self, id: &str) {
        self.inner
            .verified
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(id);
    }

    /// IDs of published working sets, for startup reconciliation against the
    /// catalog. Only canonical-UUID names of no-follow subvolume roots are
    /// listed; anything else in `working/` is ignored, never adopted. Each ID
    /// still has to go through `discover_working` before it is used or deleted.
    pub async fn working_ids(&self) -> Result<Vec<String>> {
        let _guard = self.inner.operations.lock().await;
        self.prepare()?;
        let directory = open_directory(&self.root().join("working"))?;
        let mut ids = Vec::new();
        for name in directory_names(&directory)? {
            let Some(text) = name.to_str() else { continue };
            if canonical_uuid(text) && entry_is_subvolume(&directory, &name)? {
                ids.push(text.to_owned());
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// Deletes writable subvolumes this module left in `staging/`
    /// (`working-<uuid>`, `clone-<uuid>`) that were created more than a second
    /// before this handle, i.e. by a previous process: failed or power-lost creates and clones that
    /// were never published. Each is identity-checked (root-owned, not group/
    /// world-writable, subvolume root, writable, no nested subvolumes, not
    /// mounted) and deleted by verified subvolume ID. Anything else is left for
    /// explicit recovery. Returns the number deleted.
    pub async fn sweep_staging(&self) -> Result<usize> {
        let _guard = self.inner.operations.lock().await;
        self.prepare()?;
        let staging = self.root().join("staging");
        let directory = open_directory(&staging)?;
        let table = mount_table()?;
        let mut deleted = 0;
        for name in directory_names(&directory)? {
            let Some(text) = name.to_str() else { continue };
            if !staging_name(text) || !entry_is_subvolume(&directory, &name)? {
                continue;
            }
            let path = staging.join(text);
            // Mode 0700 is applied just after creation; a crash in between
            // leaves the creation mode, which is still root-owned and 0755.
            validate_owned_directory(&path, false)?;
            let subvolume = open_subvolume(&path)?;
            let stamp = subvolume_stamp(&subvolume)?;
            // otime comes from the kernel's coarse clock, which can trail the
            // precise start time by a tick; a margin keeps in-flight objects of
            // this process out (an older remnant waits for the next start).
            if stamp.readonly || stamp.created + STAGING_SWEEP_MARGIN >= self.inner.started {
                continue;
            }
            ensure_no_nested_fd(&subvolume)?;
            ensure!(
                !tree_is_mounted(&path, &table)?,
                "staging remnant is mounted: {}",
                path.display()
            );
            drop(subvolume);
            btrfs_delete(&path, Some(&stamp.uuid.to_string())).await?;
            deleted += 1;
        }
        Ok(deleted)
    }

    fn staging(&self, kind: &str) -> PathBuf {
        self.root()
            .join("staging")
            .join(format!("{kind}-{}", Uuid::new_v4()))
    }
}

fn directory_names(directory: &File) -> Result<Vec<OsString>> {
    fs::read_dir(fd_path(directory))?
        .map(|entry| Ok(entry?.file_name()))
        .collect()
}

fn canonical_uuid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|uuid| !uuid.is_nil() && uuid.to_string() == text)
}

/// Names this module gives staging subvolumes (see `Storage::staging`).
fn staging_name(text: &str) -> bool {
    ["working-", "clone-"]
        .iter()
        .any(|kind| text.strip_prefix(kind).is_some_and(canonical_uuid))
}

/// A no-follow check that `name` in `directory` is a Btrfs subvolume root.
fn entry_is_subvolume(directory: &File, name: &OsStr) -> Result<bool> {
    let name = CString::new(name.as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: a live directory fd, terminated name and writable stat buffer.
    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(error).context("inspect storage entry");
    }
    // SAFETY: fstatat succeeded and initialized stat.
    let stat = unsafe { stat.assume_init() };
    Ok(stat.st_mode & libc::S_IFMT == libc::S_IFDIR && stat.st_ino == BTRFS_FIRST_FREE_OBJECTID)
}

/// The service marker of a working set or checkpoint. Objects of the former
/// OverlayFS profile (marker version 1, or no marker) are refused, not migrated.
fn validate_profile(path: &Path) -> Result<()> {
    let profile: StoredProfile = read_json_nofollow(&path.join(MARKER)).with_context(|| {
        format!(
            "{} has no {FILESYSTEM_PROFILE} marker; objects of the former OverlayFS \
             profile are not migrated (delete it)",
            path.display()
        )
    })?;
    ensure!(
        profile.version == PROFILE_VERSION && profile.filesystem_profile == FILESYSTEM_PROFILE,
        "{} uses filesystem profile {} (version {}); this host supports only {FILESYSTEM_PROFILE} \
         and does not migrate older objects (delete it)",
        path.display(),
        profile.filesystem_profile,
        profile.version
    );
    ensure_rootfs(path)
}

/// The parent path has already passed storage-object validation. Do not follow
/// the image itself or read its contents: its logical length is the disk size,
/// independent of how many blocks a sparse image has allocated.
fn disk_image_bytes(path: &Path) -> Result<u64> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect root disk {}", path.display()))?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "{} is not a plain disk image",
        path.display()
    );
    let bytes = metadata.len();
    validate_disk_image_bytes(bytes)
        .with_context(|| format!("invalid root disk {}", path.display()))?;
    Ok(bytes)
}

fn validate_disk_image_bytes(bytes: u64) -> Result<()> {
    ensure!(bytes >= 1 << 30, "root disk must be at least 1 GiB");
    ensure!(bytes <= i64::MAX as u64, "root disk exceeds i64::MAX bytes");
    // Existing legacy images retain their exact capacity, including unaligned
    // lengths. New explicit/default sizes are alignment-validated elsewhere.
    Ok(())
}

/// `bundle/rootfs` exists as a real directory of the same subvolume.
fn ensure_rootfs(path: &Path) -> Result<()> {
    let root = fs::symlink_metadata(path)?;
    for part in ["bundle", ROOTFS] {
        let metadata = fs::symlink_metadata(path.join(part))
            .with_context(|| format!("{} has no {part}", path.display()))?;
        ensure!(
            metadata.is_dir() && metadata.dev() == root.dev() && metadata.ino() != 256,
            "{}/{part} is not a plain directory of the subvolume",
            path.display()
        );
    }
    Ok(())
}

pub(crate) fn immutable_subvolume(path: &Path) -> Result<PathBuf> {
    immutable_subvolume_in(path, &mount_table()?)
}

fn immutable_subvolume_in(path: &Path, table: &[MountEntry]) -> Result<PathBuf> {
    validate_absolute(path)?;
    // Every component is checked without following links. Within a sealed image
    // some directory ownership/modes are image data, not service ownership.
    let mut current = PathBuf::from("/");
    let mut subvolume = None;
    for component in path.components().skip(1) {
        current.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&current)?;
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "symlink or non-directory in an immutable base path"
        );
        if metadata.ino() == 256 && ensure_btrfs(&current).is_ok() {
            subvolume = Some(current.clone());
        }
    }
    let subvolume = subvolume.context("base is not in a Btrfs subvolume")?;
    let directory = open_subvolume(&subvolume)?;
    ensure!(
        subvolume_stamp(&directory)?.readonly,
        "base Btrfs subvolume is writable"
    );
    ensure_no_nested_fd(&directory)?;
    ensure!(
        !table.iter().any(|entry| entry.mountpoint.starts_with(path)),
        "immutable base contains a host mount"
    );
    Ok(subvolume)
}

pub(crate) fn has_mount_below(path: &Path) -> Result<bool> {
    Ok(mount_table()?
        .iter()
        .any(|entry| entry.mountpoint.starts_with(path)))
}

pub(crate) fn require_root() -> Result<()> {
    // SAFETY: geteuid has no arguments or memory-safety preconditions.
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "runsc host storage requires root"
    );
    Ok(())
}

pub(crate) fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= 128,
        "invalid storage object ID length"
    );
    ensure!(
        id.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "storage object ID must contain only ASCII letters, digits, '-' or '_'"
    );
    Ok(())
}

pub(crate) fn validate_uuid(uuid: &str) -> Result<()> {
    let parsed = Uuid::parse_str(uuid).context("invalid Btrfs UUID")?;
    ensure!(
        !parsed.is_nil() && parsed.to_string() == uuid,
        "Btrfs UUID must be canonical and non-nil"
    );
    Ok(())
}

pub(crate) fn validate_absolute(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && path != Path::new("/"),
        "expected an absolute non-root path"
    );
    ensure!(
        path.components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_))),
        "path contains traversal"
    );
    // Path::components normalizes interior '.'; reject it in the original bytes.
    ensure!(
        !path
            .as_os_str()
            .as_bytes()
            .split(|byte| *byte == b'/')
            .any(|part| part == b"." || part == b".."),
        "path contains traversal"
    );
    ensure!(
        !path.as_os_str().as_bytes().contains(&0),
        "path contains NUL"
    );
    Ok(())
}

pub(crate) fn ensure_root(path: &Path) -> Result<()> {
    require_root()?;
    validate_absolute(path)?;
    let mut current = PathBuf::from("/");
    for component in path.components().skip(1) {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(_) => validate_owned_directory(&current, false)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::DirBuilder::new().mode(0o700).create(&current)?;
                validate_owned_directory(&current, true)?;
                sync_directory(current.parent().context("directory parent")?)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    validate_owned_directory(path, true)
}

pub(crate) fn validate_owned_directory(path: &Path, private: bool) -> Result<()> {
    validate_owned_directory_uid(path, private, 0)
}

fn validate_owned_directory_uid(path: &Path, private: bool, owner_uid: u32) -> Result<()> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "not a no-follow directory: {}",
        path.display()
    );
    if owner_uid == 0 {
        ensure!(
            metadata.uid() == 0,
            "directory is not root-owned: {}",
            path.display()
        );
    } else {
        ensure!(
            metadata.uid() == owner_uid,
            "directory is not owned by uid {owner_uid}: {}",
            path.display()
        );
    }
    let forbidden = if private { 0o077 } else { 0o022 };
    ensure!(
        metadata.mode() & forbidden == 0,
        "untrusted directory permissions: {}",
        path.display()
    );
    Ok(())
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<()> {
    if create_private_dir(path)? {
        sync_directory(path.parent().context("directory parent")?)?;
    }
    Ok(())
}

/// Returns whether the directory was created.
fn create_private_dir(path: &Path) -> Result<bool> {
    create_private_dir_with(path, 0, || {})
}

fn create_private_dir_with(
    path: &Path,
    owner_uid: u32,
    before_create: impl FnOnce(),
) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => validate_owned_directory_uid(path, true, owner_uid).map(|()| false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            validate_owned_directory_uid(
                path.parent().context("directory parent")?,
                true,
                owner_uid,
            )?;
            before_create();
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {
                    validate_owned_directory_uid(path, true, owner_uid)?;
                    Ok(true)
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    validate_owned_directory_uid(path, true, owner_uid).map(|()| false)
                }
                Err(error) => Err(error.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn acquire_lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == 0
            && metadata.mode() & 0o077 == 0
            && metadata.nlink() == 1,
        "untrusted storage lock"
    );
    // SAFETY: the fd is live and flock does not retain borrowed memory.
    ensure!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "another host service owns this storage root: {}",
        std::io::Error::last_os_error()
    );
    Ok(file)
}

pub(crate) fn open_directory(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?)
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(crate) fn ensure_btrfs(path: &Path) -> Result<()> {
    ensure_btrfs_fd(&open_directory(path)?)
}

fn ensure_btrfs_fd(directory: &File) -> Result<()> {
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the descriptor is live and info points to enough writable memory.
    ensure!(
        unsafe { libc::fstatfs(directory.as_raw_fd(), info.as_mut_ptr()) } == 0,
        "stat filesystem: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: fstatfs succeeded.
    ensure!(
        unsafe { info.assume_init() }.f_type == BTRFS_MAGIC,
        "configured storage is not Btrfs"
    );
    Ok(())
}

fn object_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn ensure_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => bail!("destination already exists: {}", path.display()),
        Err(error) => Err(error.into()),
    }
}

/// Atomic, durable publication: rename, then sync both directory entries.
pub(crate) fn publish_directory(source: &Path, destination: &Path) -> Result<()> {
    rename_noreplace(source, destination)?;
    sync_directory(destination.parent().context("destination parent")?)?;
    sync_directory(source.parent().context("staging parent")?)
}

/// Atomic but not separately synced; durable with the next Btrfs commit.
pub(crate) fn rename_noreplace(source: &Path, destination: &Path) -> Result<()> {
    let source_c = CString::new(source.as_os_str().as_bytes())?;
    let destination_c = CString::new(destination.as_os_str().as_bytes())?;
    // SAFETY: both paths are terminated; RENAME_NOREPLACE prevents overwriting
    // an object between validation and publication. There is no copy fallback.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source_c.as_ptr(),
            libc::AT_FDCWD,
            destination_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    ensure!(
        result == 0,
        "publish {}: {}",
        destination.display(),
        std::io::Error::last_os_error()
    );
    Ok(())
}

pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    open_directory(path)?
        .sync_all()
        .with_context(|| format!("sync directory {}", path.display()))
}

pub(crate) fn write_json_new<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_json_new_unsynced(path, value)?
        .sync_all()
        .context("sync service metadata")?;
    sync_directory(path.parent().context("metadata parent")?)
}

fn write_json_new_unsynced<T: Serialize>(path: &Path, value: &T) -> Result<File> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    Ok(file)
}

pub(crate) fn read_json_nofollow<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == 0
            && metadata.nlink() == 1
            && metadata.mode() & 0o022 == 0,
        "untrusted service metadata"
    );
    ensure!(
        metadata.len() <= OUTPUT_LIMIT as u64,
        "service metadata is too large"
    );
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= OUTPUT_LIMIT, "service metadata is too large");
    Ok(serde_json::from_slice(&bytes)?)
}

// Btrfs ioctls, issued on descriptors opened with O_NOFOLLOW|O_DIRECTORY. These
// replace the btrfs CLI on the hot path: each CLI call cost a process spawn plus,
// for `subvolume list`, a full tree search. Layouts are from <linux/btrfs.h>.
const BTRFS_IOC_SYNC: libc::c_ulong = 0x9408;
const BTRFS_IOC_SNAP_CREATE_V2: libc::c_ulong = 0x5000_9417;
const BTRFS_IOC_SUBVOL_CREATE_V2: libc::c_ulong = 0x5000_9418;
const BTRFS_IOC_SUBVOL_GETFLAGS: libc::c_ulong = 0x8008_9419;
const BTRFS_IOC_SUBVOL_SETFLAGS: libc::c_ulong = 0x4008_941a;
const BTRFS_IOC_START_SYNC: libc::c_ulong = 0x8008_9418;
const BTRFS_IOC_WAIT_SYNC: libc::c_ulong = 0x4008_9416;
const BTRFS_IOC_GET_SUBVOL_INFO: libc::c_ulong = 0x81f8_943c;
const BTRFS_IOC_GET_SUBVOL_ROOTREF: libc::c_ulong = 0xd000_943d;
const BTRFS_IOC_SNAP_DESTROY_V2: libc::c_ulong = 0x5000_943f;
const BTRFS_SUBVOL_RDONLY: u64 = 1 << 1;
const BTRFS_SUBVOL_SPEC_BY_ID: u64 = 1 << 4;
const BTRFS_FIRST_FREE_OBJECTID: u64 = 256;
const BTRFS_SUBVOL_NAME_MAX: usize = 4039;

#[repr(C)]
struct VolArgsV2 {
    fd: i64,
    transid: u64,
    flags: u64,
    unused: [u64; 4],
    /// Union of `name[BTRFS_SUBVOL_NAME_MAX + 1]`, `devid` and `subvolid`.
    name: [u8; BTRFS_SUBVOL_NAME_MAX + 1],
}

#[repr(C)]
struct IoctlTimespec {
    sec: u64,
    nsec: u32,
}

#[repr(C)]
struct SubvolInfoArgs {
    treeid: u64,
    name: [u8; 256],
    parent_id: u64,
    dirid: u64,
    generation: u64,
    flags: u64,
    uuid: [u8; 16],
    parent_uuid: [u8; 16],
    received_uuid: [u8; 16],
    ctransid: u64,
    otransid: u64,
    stransid: u64,
    rtransid: u64,
    ctime: IoctlTimespec,
    otime: IoctlTimespec,
    stime: IoctlTimespec,
    rtime: IoctlTimespec,
    reserved: [u64; 8],
}

#[repr(C)]
struct RootRef {
    treeid: u64,
    dirid: u64,
}

#[repr(C)]
struct SubvolRootrefArgs {
    min_treeid: u64,
    rootref: [RootRef; 255],
    num_items: u8,
    align: [u8; 7],
}

const _: () = {
    assert!(std::mem::size_of::<VolArgsV2>() == 4096);
    assert!(std::mem::size_of::<SubvolInfoArgs>() == 504);
    assert!(std::mem::offset_of!(SubvolInfoArgs, uuid) == 296);
    assert!(std::mem::offset_of!(SubvolInfoArgs, ctransid) == 344);
    assert!(std::mem::size_of::<SubvolRootrefArgs>() == 4096);
};

/// # Safety
/// `arg` must point to memory of the size and layout `request` encodes.
unsafe fn ioctl_raw(
    fd: &File,
    request: libc::c_ulong,
    arg: *mut libc::c_void,
) -> std::io::Result<()> {
    retry_ioctl(|| {
        // SAFETY: forwarded from the caller; the fd is live for the call.
        unsafe { libc::ioctl(fd.as_raw_fd(), request as _, arg) }
    })
}

fn retry_ioctl(mut call: impl FnMut() -> libc::c_int) -> std::io::Result<()> {
    loop {
        // ioctl may return positive success values; errno is meaningful only
        // after a negative result (GET_SUBVOL_INFO returns 1 on Linux 6.8).
        if call() >= 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// The local identity and change markers of one subvolume root. A read-only
/// subvolume cannot change while it stays read-only, and flipping it writable,
/// editing and resealing moves its generation/ctransid, so an unchanged stamp
/// lets a cache skip re-reading immutable content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SubvolStamp {
    pub device: u64,
    pub treeid: u64,
    pub uuid: Uuid,
    pub generation: u64,
    pub ctransid: u64,
    pub readonly: bool,
    /// Creation time (otime) since the Unix epoch.
    pub created: Duration,
}

/// Opens `path` without following a final symlink and requires a Btrfs
/// subvolume root on it. Intermediate components are service-owned.
pub(crate) fn open_subvolume(path: &Path) -> Result<File> {
    let directory = open_directory(path).with_context(|| format!("open {}", path.display()))?;
    let metadata = directory.metadata()?;
    ensure!(
        metadata.is_dir() && metadata.ino() == BTRFS_FIRST_FREE_OBJECTID,
        "object is not a Btrfs subvolume root: {}",
        path.display()
    );
    ensure_btrfs_fd(&directory)?;
    Ok(directory)
}

pub(crate) fn subvolume_stamp(directory: &File) -> Result<SubvolStamp> {
    // SAFETY: SubvolInfoArgs is plain old data; all-zero is a valid value.
    let mut info: SubvolInfoArgs = unsafe { std::mem::zeroed() };
    // SAFETY: the buffer has the exact size/layout of the ioctl's output.
    unsafe { ioctl_raw(directory, BTRFS_IOC_GET_SUBVOL_INFO, (&raw mut info).cast()) }
        .context("BTRFS_IOC_GET_SUBVOL_INFO")?;
    let mut flags = 0_u64;
    // SAFETY: GETFLAGS writes one u64.
    unsafe {
        ioctl_raw(
            directory,
            BTRFS_IOC_SUBVOL_GETFLAGS,
            (&raw mut flags).cast(),
        )
    }
    .context("BTRFS_IOC_SUBVOL_GETFLAGS")?;
    stamp_from_info(&info, flags, directory.metadata()?.dev())
}

fn stamp_from_info(info: &SubvolInfoArgs, flags: u64, device: u64) -> Result<SubvolStamp> {
    let uuid = Uuid::from_bytes(info.uuid);
    ensure!(!uuid.is_nil(), "Btrfs subvolume has a nil UUID");
    ensure!(
        info.treeid >= BTRFS_FIRST_FREE_OBJECTID,
        "not a Btrfs subvolume tree"
    );
    Ok(SubvolStamp {
        device,
        treeid: info.treeid,
        uuid,
        generation: info.generation,
        ctransid: info.ctransid,
        readonly: flags & BTRFS_SUBVOL_RDONLY != 0,
        created: Duration::new(info.otime.sec, info.otime.nsec.min(999_999_999)),
    })
}

pub(crate) fn stamp_path(path: &Path) -> Result<SubvolStamp> {
    subvolume_stamp(&open_subvolume(path)?)
}

/// Splits a service path into a no-follow parent descriptor and a plain name.
fn parent_and_name(path: &Path) -> Result<(File, Vec<u8>)> {
    validate_absolute(path)?;
    let name = path
        .file_name()
        .context("subvolume path has no name")?
        .as_bytes()
        .to_vec();
    ensure!(
        !name.is_empty() && name.len() <= BTRFS_SUBVOL_NAME_MAX && !name.contains(&b'/'),
        "invalid subvolume name"
    );
    let parent = open_directory(path.parent().context("subvolume parent")?)?;
    ensure_btrfs_fd(&parent)?;
    Ok((parent, name))
}

fn vol_args(name: &[u8], fd: i64, flags: u64) -> Box<VolArgsV2> {
    let mut args = Box::new(VolArgsV2 {
        fd,
        transid: 0,
        flags,
        unused: [0; 4],
        name: [0; BTRFS_SUBVOL_NAME_MAX + 1],
    });
    args.name[..name.len()].copy_from_slice(name);
    args
}

/// Transaction joins can wait on a concurrent commit; keep them off the reactor.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await?
}

pub(crate) async fn btrfs_create(path: &Path) -> Result<()> {
    let path = path.to_owned();
    blocking(move || {
        let (parent, name) = parent_and_name(&path)?;
        let mut args = vol_args(&name, 0, 0);
        // SAFETY: args is a complete btrfs_ioctl_vol_args_v2.
        unsafe { ioctl_raw(&parent, BTRFS_IOC_SUBVOL_CREATE_V2, (&raw mut *args).cast()) }
            .with_context(|| format!("create Btrfs subvolume {}", path.display()))
    })
    .await
}

/// Snapshots the subvolume at `source` to the new name `destination`. The
/// kernel flushes the source's delalloc and commits the transaction itself,
/// so a returned snapshot is already durable.
pub(crate) async fn btrfs_snapshot(
    source: &Path,
    destination: &Path,
    readonly: bool,
) -> Result<()> {
    let (source, destination) = (source.to_owned(), destination.to_owned());
    blocking(move || {
        let source_fd = open_subvolume(&source)?;
        let (parent, name) = parent_and_name(&destination)?;
        let flags = if readonly { BTRFS_SUBVOL_RDONLY } else { 0 };
        let mut args = vol_args(&name, source_fd.as_raw_fd().into(), flags);
        // SAFETY: args is complete and names a live source descriptor.
        unsafe { ioctl_raw(&parent, BTRFS_IOC_SNAP_CREATE_V2, (&raw mut *args).cast()) }
            .with_context(|| format!("snapshot {} to {}", source.display(), destination.display()))
    })
    .await
}

/// Deletes exactly the tree whose identity was verified on an open descriptor
/// (by subvolume ID, not by a re-resolved name), then commits.
pub(crate) async fn btrfs_delete(path: &Path, expected_uuid: Option<&str>) -> Result<()> {
    let path = path.to_owned();
    let expected_uuid = expected_uuid.map(str::to_owned);
    blocking(move || {
        let (parent, _) = parent_and_name(&path)?;
        // Each subvolume has its own st_dev; the kernel itself refuses an ID
        // from another filesystem than the parent descriptor's.
        let stamp = stamp_path(&path)?;
        if let Some(expected) = &expected_uuid {
            ensure!(
                &stamp.uuid.to_string() == expected,
                "Btrfs UUID changed before deletion"
            );
        }
        let mut args = vol_args(&[], 0, BTRFS_SUBVOL_SPEC_BY_ID);
        args.name[..8].copy_from_slice(&stamp.treeid.to_ne_bytes());
        // SAFETY: args is complete; the union holds the subvolume ID.
        unsafe { ioctl_raw(&parent, BTRFS_IOC_SNAP_DESTROY_V2, (&raw mut *args).cast()) }
            .with_context(|| format!("delete Btrfs subvolume {}", path.display()))?;
        commit(&parent)
    })
    .await
}

/// Commits the running transaction without flushing other roots' delalloc.
fn commit(directory: &File) -> Result<()> {
    let mut transid = 0_u64;
    // SAFETY: START_SYNC writes one u64 transaction ID.
    unsafe { ioctl_raw(directory, BTRFS_IOC_START_SYNC, (&raw mut transid).cast()) }
        .context("BTRFS_IOC_START_SYNC")?;
    // SAFETY: WAIT_SYNC reads one u64 transaction ID.
    unsafe { ioctl_raw(directory, BTRFS_IOC_WAIT_SYNC, (&raw mut transid).cast()) }
        .context("BTRFS_IOC_WAIT_SYNC")
}

/// `btrfs filesystem sync`: flush delalloc, then commit.
pub(crate) async fn btrfs_sync(path: &Path) -> Result<()> {
    let path = path.to_owned();
    blocking(move || {
        let directory = open_directory(&path)?;
        ensure_btrfs_fd(&directory)?;
        // SAFETY: BTRFS_IOC_SYNC takes no argument.
        unsafe { ioctl_raw(&directory, BTRFS_IOC_SYNC, std::ptr::null_mut()) }
            .context("BTRFS_IOC_SYNC")
    })
    .await
}

pub(crate) fn btrfs_uuid(path: &Path) -> Result<String> {
    Ok(stamp_path(path)?.uuid.to_string())
}

pub(crate) async fn btrfs_set_readonly(path: &Path) -> Result<()> {
    btrfs_sync(path).await?;
    let target = path.to_owned();
    blocking(move || {
        let directory = open_subvolume(&target)?;
        let mut flags = 0_u64;
        // SAFETY: GETFLAGS writes one u64.
        unsafe {
            ioctl_raw(
                &directory,
                BTRFS_IOC_SUBVOL_GETFLAGS,
                (&raw mut flags).cast(),
            )
        }
        .context("BTRFS_IOC_SUBVOL_GETFLAGS")?;
        flags |= BTRFS_SUBVOL_RDONLY;
        // SAFETY: SETFLAGS reads one u64.
        unsafe {
            ioctl_raw(
                &directory,
                BTRFS_IOC_SUBVOL_SETFLAGS,
                (&raw mut flags).cast(),
            )
        }
        .context("BTRFS_IOC_SUBVOL_SETFLAGS")?;
        ensure!(
            subvolume_stamp(&directory)?.readonly,
            "failed to seal Btrfs subvolume"
        );
        Ok(())
    })
    .await?;
    btrfs_sync(path).await
}

/// Equivalent of `btrfs subvolume list -o`: any child subvolume of this tree,
/// at any depth inside it, is a root reference of the tree.
pub(crate) fn ensure_no_nested_subvolumes(path: &Path) -> Result<()> {
    ensure_no_nested_fd(&open_subvolume(path)?)
}

fn ensure_no_nested_fd(directory: &File) -> Result<()> {
    // SAFETY: plain old data; all-zero asks for references from tree ID 0.
    let mut args: Box<SubvolRootrefArgs> = Box::new(unsafe { std::mem::zeroed() });
    // SAFETY: args has the exact in/out layout of the ioctl.
    let result = unsafe {
        ioctl_raw(
            directory,
            BTRFS_IOC_GET_SUBVOL_ROOTREF,
            (&raw mut *args).cast(),
        )
    };
    match result {
        Ok(()) => ensure!(
            args.num_items == 0,
            "nested Btrfs subvolumes are not supported; refusing incomplete capture/deletion"
        ),
        // More than 255 references.
        Err(error) if error.raw_os_error() == Some(libc::EOVERFLOW) => {
            bail!("nested Btrfs subvolumes are not supported; refusing incomplete capture/deletion")
        }
        Err(error) => return Err(error).context("BTRFS_IOC_GET_SUBVOL_ROOTREF"),
    }
    Ok(())
}

/// An allowlisted executable, clean environment, null stdin, bounded output,
/// deadline, and kill/reap on failure. Image values are always argv data.
pub(crate) async fn run_command(
    program: &str,
    args: &[OsString],
    deadline: Duration,
) -> Result<Vec<u8>> {
    ensure!(
        matches!(program, "/usr/bin/skopeo" | "/usr/bin/umoci"),
        "host executable is not allowlisted"
    );
    let metadata =
        fs::symlink_metadata(program).with_context(|| format!("required host tool {program}"))?;
    ensure!(
        metadata.is_file()
            && !metadata.file_type().is_symlink()
            && metadata.uid() == 0
            && metadata.mode() & 0o022 == 0,
        "untrusted host executable {program}"
    );
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/root")
        .env("LANG", "C")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawn {program}"))?;
    let stdout = child.stdout.take().context("command stdout")?;
    let stderr = child.stderr.take().context("command stderr")?;
    let result = tokio::time::timeout(deadline, async {
        tokio::try_join!(child.wait(), read_output(stdout), read_output(stderr))
    })
    .await;
    match result {
        Ok(Ok((status, stdout, stderr))) => {
            ensure!(
                status.success(),
                "{program} failed ({status}): {}",
                String::from_utf8_lossy(&stderr).trim()
            );
            Ok(stdout)
        }
        other => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            match other {
                Err(_) => bail!(
                    "{program} timed out after {} seconds; retained resources require reconciliation",
                    deadline.as_secs()
                ),
                Ok(Err(error)) => Err(error).with_context(|| format!("read/wait for {program}")),
                Ok(Ok(_)) => unreachable!(),
            }
        }
    }
}

async fn read_output(reader: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    reader
        .take(OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut output)
        .await?;
    if output.len() > OUTPUT_LIMIT {
        return Err(std::io::Error::other("host command output limit exceeded"));
    }
    Ok(output)
}

#[derive(Debug)]
struct MountEntry {
    device: String,
    root: PathBuf,
    mountpoint: PathBuf,
    filesystem: String,
    options: Vec<String>,
}

impl MountEntry {
    fn option(&self, key: &str) -> Option<&str> {
        self.options.iter().find_map(|option| {
            option
                .split_once('=')
                .filter(|(name, _)| *name == key)
                .map(|(_, value)| value)
        })
    }
}

fn mount_table() -> Result<Vec<MountEntry>> {
    parse_mountinfo(&fs::read_to_string("/proc/self/mountinfo")?)
}

fn parse_mountinfo(text: &str) -> Result<Vec<MountEntry>> {
    text.lines()
        .map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            let separator = fields
                .iter()
                .position(|field| *field == "-")
                .context("invalid mountinfo separator")?;
            ensure!(
                separator >= 6 && fields.len() >= separator + 4,
                "invalid mountinfo entry"
            );
            Ok(MountEntry {
                device: fields[2].into(),
                root: PathBuf::from(decode_mount_field(fields[3])?),
                mountpoint: PathBuf::from(decode_mount_field(fields[4])?),
                filesystem: fields[separator + 1].into(),
                options: fields[separator + 3]
                    .split(',')
                    .map(str::to_owned)
                    .collect(),
            })
        })
        .collect()
}

fn decode_mount_field(field: &str) -> Result<OsString> {
    let mut bytes = Vec::new();
    let source = field.as_bytes();
    let mut i = 0;
    while i < source.len() {
        if source[i] == b'\\' {
            ensure!(i + 3 < source.len(), "invalid mountinfo escape");
            let code = &source[i + 1..i + 4];
            ensure!(
                matches!(code, b"040" | b"011" | b"012" | b"134"),
                "unsupported mountinfo escape"
            );
            bytes.push((code[0] - b'0') * 64 + (code[1] - b'0') * 8 + code[2] - b'0');
            i += 4;
        } else {
            bytes.push(source[i]);
            i += 1;
        }
    }
    Ok(OsStr::from_bytes(&bytes).to_owned())
}

fn ensure_unmounted(path: &Path) -> Result<()> {
    let table = mount_table()?;
    ensure!(
        !tree_is_mounted(path, &table)?,
        "storage object is still mounted or referenced by an OverlayFS mount: {}",
        path.display()
    );
    Ok(())
}

fn tree_is_mounted(path: &Path, table: &[MountEntry]) -> Result<bool> {
    let containing = table
        .iter()
        .filter(|entry| path.starts_with(&entry.mountpoint))
        .max_by_key(|entry| entry.mountpoint.components().count())
        .context("storage object has no containing mount")?;
    let filesystem_path = containing
        .root
        .join(path.strip_prefix(&containing.mountpoint)?);
    for entry in table {
        if entry.mountpoint.starts_with(path) {
            return Ok(true);
        }
        if entry.device == containing.device
            && !path.starts_with(&entry.mountpoint)
            && entry.root.starts_with(&filesystem_path)
        {
            return Ok(true); // a bind/subvolume alias, even outside the service root
        }
        if entry.filesystem == "overlay" {
            for key in ["upperdir", "workdir", "lowerdir"] {
                if let Some(value) = entry.option(key) {
                    for part in value.split(':') {
                        let source = PathBuf::from(decode_mount_field(part)?);
                        if source.starts_with(path) || path.starts_with(&source) {
                            return Ok(true);
                        }
                    }
                }
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_image_metadata_reports_sparse_length_and_rejects_non_plain_images() {
        let temporary = std::env::temp_dir().join(format!("bruh-disk-test-{}", Uuid::new_v4()));
        fs::create_dir(&temporary).unwrap();
        let disk = temporary.join(crate::firecracker::DISK);
        assert!(disk_image_bytes(&disk).is_err());
        let file = File::create(&disk).unwrap();
        for bytes in [0, (1 << 30) - 4096, (1 << 30) - 1] {
            file.set_len(bytes).unwrap();
            assert!(disk_image_bytes(&disk).is_err(), "{bytes}");
        }
        for bytes in [1 << 30, (1 << 30) + 1, (1 << 30) + 4096, 32 << 30] {
            file.set_len(bytes).unwrap();
            assert_eq!(disk_image_bytes(&disk).unwrap(), bytes);
        }
        let link = temporary.join("link");
        std::os::unix::fs::symlink(&disk, &link).unwrap();
        assert!(disk_image_bytes(&link).is_err());
        fs::remove_file(&link).unwrap();
        fs::hard_link(&disk, &link).unwrap();
        assert!(disk_image_bytes(&disk).is_err());
        assert!(disk_image_bytes(&link).is_err());
        assert!(disk_image_bytes(&temporary).is_err());
        drop(file);
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn disk_image_size_bounds_are_checked_without_allocating_images() {
        for bytes in [0, (1 << 30) - 4096, (1 << 30) - 1, 1 << 63, u64::MAX] {
            assert!(validate_disk_image_bytes(bytes).is_err(), "{bytes}");
        }
        for bytes in [1 << 30, (1 << 30) + 1, (1 << 30) + 4096, i64::MAX as u64] {
            validate_disk_image_bytes(bytes).unwrap();
        }
    }

    #[test]
    fn create_private_dir_handles_concurrent_already_exists_and_validates_owner() {
        let uid = unsafe { libc::geteuid() };
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("root");
        fs::DirBuilder::new().mode(0o700).create(&parent).unwrap();

        // A racing peer creates a valid private directory between NotFound and create.
        let raced_ok = parent.join("daemon-ok");
        let created = create_private_dir_with(&raced_ok, uid, || {
            fs::DirBuilder::new().mode(0o700).create(&raced_ok).unwrap();
        })
        .unwrap();
        assert!(!created);

        // A racing peer creates an untrusted directory (too permissive or symlink).
        let raced_mode = parent.join("daemon-bad-mode");
        assert!(
            create_private_dir_with(&raced_mode, uid, || {
                fs::DirBuilder::new()
                    .mode(0o755)
                    .create(&raced_mode)
                    .unwrap();
                fs::set_permissions(&raced_mode, fs::Permissions::from_mode(0o755)).unwrap();
            })
            .is_err()
        );
        let raced_link = parent.join("daemon-bad-link");
        assert!(
            create_private_dir_with(&raced_link, uid, || {
                std::os::unix::fs::symlink(&raced_ok, &raced_link).unwrap();
            })
            .is_err()
        );

        // Real concurrent callers racing to create the same private directory
        // all succeed, with exactly one creator.
        let concurrent = Arc::new(parent.join("daemon-concurrent"));
        let threads = 16;
        let barrier = Arc::new(std::sync::Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let barrier = barrier.clone();
            let concurrent = concurrent.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                create_private_dir_with(&concurrent, uid, || {}).unwrap()
            }));
        }
        let created_count = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|&created| created)
            .count();
        assert_eq!(created_count, 1);
    }

    fn ioctl_response(result: libc::c_int, error: libc::c_int) -> libc::c_int {
        // SAFETY: Linux exposes this thread's writable errno slot.
        unsafe { *libc::__errno_location() = error };
        result
    }

    #[test]
    fn ioctl_nonnegative_results_ignore_stale_errno() {
        for result in [0, 1, libc::c_int::MAX] {
            let mut calls = 0;
            retry_ioctl(|| {
                calls += 1;
                assert_eq!(calls, 1, "successful ioctl must not retry");
                ioctl_response(result, libc::EINTR)
            })
            .unwrap();
        }
    }

    #[test]
    fn ioctl_retries_eintr_then_accepts_positive_success() {
        let mut calls = 0;
        retry_ioctl(|| {
            calls += 1;
            match calls {
                1 => ioctl_response(-1, libc::EINTR),
                2 => ioctl_response(1, libc::EINTR),
                _ => panic!("successful ioctl must not retry"),
            }
        })
        .unwrap();
        assert_eq!(calls, 2);
    }

    #[test]
    fn ioctl_preserves_noninterrupted_errors_after_retry() {
        let mut calls = 0;
        let error = retry_ioctl(|| {
            calls += 1;
            match calls {
                1 => ioctl_response(-1, libc::EINTR),
                2 => ioctl_response(-1, libc::EIO),
                _ => panic!("noninterrupted ioctl failure must not retry"),
            }
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert_eq!(calls, 2);
    }

    #[test]
    fn identifiers_and_absolute_paths_reject_escape_syntax() {
        for id in [
            "",
            ".",
            "..",
            "a/b",
            "/a",
            "a:b",
            "--option=1",
            "snowman-☃",
            "a\n",
        ] {
            assert!(validate_id(id).is_err(), "{id:?}");
        }
        for id in ["sandbox_01", "d033f56f-03c4-47a2-b9cf-aaefab7ee870"] {
            validate_id(id).unwrap();
        }
        for path in ["/", "relative", "/pool/../escape", "/pool/./object"] {
            assert!(validate_absolute(Path::new(path)).is_err(), "{path}");
        }
        validate_absolute(Path::new("/pool/objects/valid")).unwrap();
    }

    #[test]
    fn subvolume_identity_is_the_local_uuid_not_parent_or_received() {
        let uuid = Uuid::parse_str("d033f56f-03c4-47a2-b9cf-aaefab7ee870").unwrap();
        // SAFETY: plain old data.
        let mut info: SubvolInfoArgs = unsafe { std::mem::zeroed() };
        info.uuid = *uuid.as_bytes();
        info.parent_uuid = *Uuid::new_v4().as_bytes();
        info.received_uuid = *Uuid::new_v4().as_bytes();
        info.treeid = 257;
        let stamp = stamp_from_info(&info, BTRFS_SUBVOL_RDONLY, 7).unwrap();
        // Same canonical text `btrfs subvolume show` printed for catalog handles.
        assert_eq!(
            stamp.uuid.to_string(),
            "d033f56f-03c4-47a2-b9cf-aaefab7ee870"
        );
        assert!(stamp.readonly);
        assert!(!stamp_from_info(&info, 0, 7).unwrap().readonly);
        info.uuid = [0; 16];
        assert!(stamp_from_info(&info, 0, 7).is_err());
    }

    #[test]
    fn reconciliation_lists_only_canonical_names_and_no_follow_subvolumes() {
        let uuid = Uuid::new_v4().to_string();
        assert!(canonical_uuid(&uuid));
        for bad in [
            "w1",
            "00000000-0000-0000-0000-000000000000",
            &uuid.to_uppercase(),
            &uuid.replace('-', ""),
        ] {
            assert!(!canonical_uuid(bad), "{bad}");
        }
        assert!(staging_name(&format!("working-{uuid}")));
        assert!(staging_name(&format!("clone-{uuid}")));
        for bad in [
            format!("base-{uuid}"),
            format!("working-{uuid}x"),
            "working-".into(),
            uuid.clone(),
        ] {
            assert!(!staging_name(&bad), "{bad}");
        }
        // Plain directories and symlinks (even to a subvolume root) are not.
        let temporary = std::env::temp_dir().join(format!("bruh-storage-test-{}", Uuid::new_v4()));
        fs::create_dir(&temporary).unwrap();
        fs::create_dir(temporary.join(&uuid)).unwrap();
        std::os::unix::fs::symlink("/", temporary.join("link")).unwrap();
        let directory = open_directory(&temporary).unwrap();
        assert!(!entry_is_subvolume(&directory, OsStr::new(&uuid)).unwrap());
        assert!(!entry_is_subvolume(&directory, OsStr::new("link")).unwrap());
        assert!(!entry_is_subvolume(&directory, OsStr::new("missing")).unwrap());
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn handles_round_trip_and_profile_is_explicit() {
        let checkpoint = Checkpoint {
            id: "checkpoint-1".into(),
            uuid: Uuid::new_v4().to_string(),
            filesystem_profile: FILESYSTEM_PROFILE.into(),
        };
        let restored: Checkpoint =
            serde_json::from_str(&serde_json::to_string(&checkpoint).unwrap()).unwrap();
        assert_eq!(restored, checkpoint);
    }

    #[test]
    fn mountinfo_detects_overlay_and_bind_aliases_outside_owned_tree() {
        let base = "10 1 0:42 /@pool /pool rw - btrfs /dev/test rw\n";
        let overlay = "11 10 0:43 / /pool/mounts/a/rootfs rw - overlay overlay rw,lowerdir=/pool/images/a/rootfs,upperdir=/pool/working/a/upper,workdir=/pool/working/a/work\n";
        let table = parse_mountinfo(&format!("{base}{overlay}")).unwrap();
        assert!(tree_is_mounted(Path::new("/pool/working/a"), &table).unwrap());
        assert!(!tree_is_mounted(Path::new("/pool/working/b"), &table).unwrap());
        let bind = "12 1 0:42 /@pool/working/a/upper/subdir /elsewhere rw - btrfs /dev/test rw\n";
        assert!(
            tree_is_mounted(
                Path::new("/pool/working/a"),
                &parse_mountinfo(&format!("{base}{bind}")).unwrap()
            )
            .unwrap()
        );
        let exact = "12 1 0:42 /@pool/working/a /elsewhere rw - btrfs /dev/test rw\n";
        assert!(
            tree_is_mounted(
                Path::new("/pool/working/a"),
                &parse_mountinfo(&format!("{base}{exact}")).unwrap()
            )
            .unwrap()
        );
        // Ancestor mounts (such as subvolid=5 at '/' or a bind of the parent
        // subvolume) do not reference or pin this subvolume.
        let top_level = "13 1 0:42 / /mnt/btrfs-top rw - btrfs /dev/test rw\n";
        let ancestor = "14 1 0:42 /@pool/working /mnt/working-parent rw - btrfs /dev/test rw\n";
        assert!(
            !tree_is_mounted(
                Path::new("/pool/working/a"),
                &parse_mountinfo(&format!("{base}{top_level}{ancestor}")).unwrap()
            )
            .unwrap()
        );
    }

    #[test]
    fn mountinfo_decodes_kernel_escapes_and_rejects_malformed_input() {
        let table = parse_mountinfo(
            "1 0 0:42 / /pool\\040with\\040space rw shared:1 - btrfs /dev/test rw\n",
        )
        .unwrap();
        assert_eq!(table[0].mountpoint, Path::new("/pool with space"));
        assert!(parse_mountinfo("1 0 bad").is_err());
        assert!(decode_mount_field("/bad\\999").is_err());
    }
}

/// Privileged checks against a real Btrfs pool. Run as root with
/// `BRUH_RUNSC_SCRATCH` naming a disposable root-owned 0700 directory on it:
/// `cargo test -p bruh-sandbox-hostd -- --ignored privileged`.
#[cfg(test)]
pub(crate) mod privileged {
    use super::*;

    pub(crate) fn scratch(name: &str) -> Option<PathBuf> {
        let root = PathBuf::from(std::env::var_os("BRUH_RUNSC_SCRATCH")?);
        let path = root.join(format!("{name}-{}", Uuid::new_v4()));
        ensure_private_dir(&path).unwrap();
        Some(path)
    }

    pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// A read-only base subvolume shaped like a materialized image.
    async fn base(root: &Path, name: &str) -> (PathBuf, String) {
        ensure_private_dir(&root.join("managed")).unwrap();
        let base = root.join("managed").join(name);
        btrfs_create(&base).await.unwrap();
        fs::create_dir_all(base.join(ROOTFS).join("usr/lib")).unwrap();
        fs::write(base.join(ROOTFS).join("base-file"), b"base").unwrap();
        std::os::unix::fs::symlink("usr/lib", base.join(ROOTFS).join("lib")).unwrap();
        btrfs_set_readonly(&base).await.unwrap();
        let uuid = btrfs_uuid(&base).unwrap();
        (base, uuid)
    }

    fn cleanup(root: PathBuf) {
        for name in ["working", "checkpoints", "staging", "managed"] {
            fs::remove_dir(root.join(name)).unwrap();
        }
        fs::remove_file(root.join(".storage.lock")).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    #[ignore = "needs root and BRUH_RUNSC_SCRATCH on a Btrfs pool"]
    fn privileged_checkpoint_publishes_read_only_and_clones() {
        let Some(root) = scratch("storage") else {
            return;
        };
        block_on(async {
            let storage = Storage::new(root.clone()).unwrap();
            let (base, uuid) = base(&root, "base").await;
            let working = storage.create_working("w1", &base, &uuid).await.unwrap();
            assert!(
                storage
                    .create_working("w9", &base, &Uuid::new_v4().to_string())
                    .await
                    .is_err()
            );
            let rootfs = storage.rootfs(&working).await.unwrap();
            assert_eq!(fs::read(rootfs.join("base-file")).unwrap(), b"base");
            fs::write(rootfs.join("note"), b"captured").unwrap();
            fs::write(rootfs.join("base-file"), b"changed").unwrap();
            assert_eq!(
                fs::read(base.join(ROOTFS).join("base-file")).unwrap(),
                b"base"
            );
            // One subvolume: every file has its own inode number.
            let mut seen = std::collections::HashSet::new();
            for i in 0..2000 {
                fs::write(rootfs.join(format!("f{i}")), b"x").unwrap();
            }
            for entry in fs::read_dir(&rootfs).unwrap() {
                let metadata = fs::symlink_metadata(entry.unwrap().path()).unwrap();
                assert!(seen.insert((metadata.dev(), metadata.ino())));
            }
            let checkpoint = storage.checkpoint(&working, "c1").await.unwrap();
            let path = storage.checkpoint_path(&checkpoint).unwrap();
            assert!(stamp_path(&path).unwrap().readonly);
            assert!(fs::write(path.join(ROOTFS).join("note"), b"x").is_err());
            assert_eq!(
                storage.discover_checkpoint("c1").await.unwrap(),
                Some(checkpoint.clone())
            );
            assert!(storage.checkpoint(&working, "c1").await.is_err());
            let clone = storage.clone_checkpoint(&checkpoint, "w2").await.unwrap();
            let cloned = storage.rootfs(&clone).await.unwrap();
            assert_eq!(fs::read(cloned.join("note")).unwrap(), b"captured");
            assert_eq!(fs::read(cloned.join("base-file")).unwrap(), b"changed");
            assert_eq!(
                storage.discover_working("w2").await.unwrap(),
                Some(clone.clone())
            );
            storage.delete_working(&clone).await.unwrap();
            // Create/clone are durable only with the next commit, so a working
            // set catalogued before a power loss may be gone: already deleted.
            storage.delete_working(&clone).await.unwrap();

            // A nested subvolume is found by root reference, at any depth.
            fs::create_dir(rootfs.join("deep")).unwrap();
            btrfs_create(&rootfs.join("deep/nested")).await.unwrap();
            assert!(storage.reopen_working(&working).await.is_err());
            assert!(storage.delete_working(&working).await.is_err());
            btrfs_delete(&rootfs.join("deep/nested"), None)
                .await
                .unwrap();
            storage.reopen_working(&working).await.unwrap();

            // A truncated or old-profile marker fails closed for use, not for
            // deletion.
            let truncated = storage.create_working("w3", &base, &uuid).await.unwrap();
            let truncated_path = storage.working_path(&truncated).unwrap();
            fs::write(
                truncated_path.join(MARKER),
                br#"{"version":1,"filesystem_profile":"btrfs-overlay-v1"}"#,
            )
            .unwrap();
            let error = storage.reopen_working(&truncated).await.unwrap_err();
            assert!(
                format!("{error:#}").contains("btrfs-overlay-v1"),
                "{error:#}"
            );
            fs::write(truncated_path.join(MARKER), b"").unwrap();
            assert!(storage.reopen_working(&truncated).await.is_err());
            assert_eq!(
                storage.discover_working("w3").await.unwrap(),
                Some(truncated.clone())
            );
            let wrong = WorkingSet {
                uuid: Uuid::new_v4().to_string(),
                ..truncated.clone()
            };
            assert!(storage.delete_working(&wrong).await.is_err());
            storage.delete_working(&truncated).await.unwrap();

            storage.delete_checkpoint(&checkpoint).await.unwrap();
            storage.delete_working(&working).await.unwrap();
            btrfs_delete(&base, None).await.unwrap();
        });
        cleanup(root);
    }

    #[test]
    #[ignore = "needs root and BRUH_RUNSC_SCRATCH on a Btrfs pool"]
    fn privileged_reconciliation_lists_working_and_sweeps_old_staging() {
        let Some(root) = scratch("reconcile") else {
            return;
        };
        block_on(async {
            let old_remnant = root.join(format!("staging/working-{}", Uuid::new_v4()));
            let old_clone = root.join(format!("staging/clone-{}", Uuid::new_v4()));
            let old_sealed = root.join(format!("staging/clone-{}", Uuid::new_v4()));
            let foreign = root.join(format!("staging/base-{}", Uuid::new_v4()));
            let (base, uuid) = base(&root, "base").await;
            let (orphan, named) = {
                let previous = Storage::new(root.clone()).unwrap();
                let orphan = previous
                    .create_working(&Uuid::new_v4().to_string(), &base, &uuid)
                    .await
                    .unwrap();
                let named = previous.create_working("w1", &base, &uuid).await.unwrap();
                btrfs_create(&old_remnant).await.unwrap();
                btrfs_create(&old_clone).await.unwrap();
                btrfs_create(&old_sealed).await.unwrap();
                btrfs_set_readonly(&old_sealed).await.unwrap();
                btrfs_create(&foreign).await.unwrap();
                (orphan, named)
            };
            fs::create_dir(root.join(format!("working/{}", Uuid::new_v4()))).unwrap();
            std::os::unix::fs::symlink(
                root.join("working").join(&orphan.id),
                root.join(format!("working/{}", Uuid::new_v4())),
            )
            .unwrap();
            std::thread::sleep(STAGING_SWEEP_MARGIN + Duration::from_millis(100));
            let storage = Storage::new(root.clone()).unwrap();
            let fresh = root.join(format!("staging/working-{}", Uuid::new_v4()));
            btrfs_create(&fresh).await.unwrap();

            assert_eq!(
                storage.working_ids().await.unwrap(),
                vec![orphan.id.clone()]
            );
            assert_eq!(storage.sweep_staging().await.unwrap(), 2);
            for (path, exists) in [
                (&old_remnant, false),
                (&old_clone, false),
                (&old_sealed, true),
                (&foreign, true),
                (&fresh, true),
            ] {
                assert_eq!(object_exists(path).unwrap(), exists, "{}", path.display());
            }
            assert_eq!(storage.sweep_staging().await.unwrap(), 0);

            let discovered = storage.discover_working(&orphan.id).await.unwrap();
            assert_eq!(discovered, Some(orphan.clone()));
            storage.delete_working(&orphan).await.unwrap();
            assert!(storage.working_ids().await.unwrap().is_empty());
            storage.delete_working(&named).await.unwrap();
            for path in [&old_sealed, &foreign, &fresh, &base] {
                btrfs_delete(path, None).await.unwrap();
            }
        });
        for entry in fs::read_dir(root.join("working")).unwrap() {
            let path = entry.unwrap().path();
            if fs::symlink_metadata(&path).unwrap().is_symlink() {
                fs::remove_file(path).unwrap();
            } else {
                fs::remove_dir(path).unwrap();
            }
        }
        cleanup(root);
    }

    /// Per-operation wall-clock costs of the sandbox hot path (`--nocapture`).
    #[test]
    #[ignore = "needs root and BRUH_RUNSC_SCRATCH on a Btrfs pool"]
    fn privileged_hot_path_timings() {
        use std::collections::BTreeMap;
        use std::time::Instant;
        let Some(root) = scratch("timing") else {
            return;
        };
        let mut samples: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
        block_on(async {
            let storage = Storage::new(root.clone()).unwrap();
            let start = Instant::now();
            storage.check().await.unwrap();
            eprintln!("profile check {:?}", start.elapsed());
            let (base, uuid) = base(&root, "base").await;
            for round in 0..8 {
                let mut time = |name, start: Instant| {
                    samples
                        .entry(name)
                        .or_default()
                        .push(start.elapsed().as_secs_f64() * 1e3)
                };
                let start = Instant::now();
                let working = storage
                    .create_working(&format!("w{round}"), &base, &uuid)
                    .await
                    .unwrap();
                time("create_working", start);
                let rootfs = storage.rootfs(&working).await.unwrap();
                fs::write(rootfs.join("note"), b"user").unwrap();
                let start = Instant::now();
                let checkpoint = storage
                    .checkpoint(&working, &format!("c{round}"))
                    .await
                    .unwrap();
                time("checkpoint", start);
                let start = Instant::now();
                storage.reopen_checkpoint(&checkpoint).await.unwrap();
                time("reopen_checkpoint", start);
                let start = Instant::now();
                let clone = storage
                    .clone_checkpoint(&checkpoint, &format!("k{round}"))
                    .await
                    .unwrap();
                time("clone_checkpoint", start);
                assert_eq!(
                    fs::read(storage.rootfs(&clone).await.unwrap().join("note")).unwrap(),
                    b"user"
                );
                let start = Instant::now();
                storage.delete_working(&clone).await.unwrap();
                time("delete_working", start);
                storage.delete_checkpoint(&checkpoint).await.unwrap();
                storage.delete_working(&working).await.unwrap();
            }
            btrfs_delete(&base, None).await.unwrap();
        });
        for (name, mut values) in samples {
            values.sort_by(f64::total_cmp);
            eprintln!(
                "{name:24} median {:8.2} ms  min {:8.2}  max {:8.2}",
                values[values.len() / 2],
                values[0],
                values[values.len() - 1]
            );
        }
        cleanup(root);
    }
}
