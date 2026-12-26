//! Atomic publication of an independent, codec-normalized journal prefix.
//!
//! The caller captures accepted records; this module never opens the source.
//! A fork is deliberately eager, even for an empty prefix. Its sidecar is local
//! storage metadata, not a conversation fact or a provider-facing Item.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use bruh_core::session::{Loaded, Meta, SessionRecord, SessionWriter};
use bruh_core::session_store::SessionStore;
use serde::{Deserialize, Serialize};
use tempfile::{Builder, NamedTempFile};

use crate::file_writer::Leased;
use crate::journal::Journal;
use crate::{absolute, fingerprint, load, path_text, private_dir, sync_dir};

const VERSION: u32 = 1;

/// The host's source identity and the immutable accepted-publication cutoff.
/// `record_count` is a logical-record cutoff, not a JSONL line count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkProvenance {
    pub source_id: String,
    pub source_agent: Option<String>,
    pub source_incarnation: String,
    pub source_generation: u64,
    pub source_publication: u64,
    pub record_count: usize,
    pub request_id: Option<String>,
    /// Effective explicit effort at capture; `None` uses the provider default.
    pub effort: Option<String>,
}

/// Effective initial settings and lineage, durably installed before discovery.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkMetadata {
    pub version: u32,
    pub destination: PathBuf,
    pub created_at_ms: u64,
    /// Effective provider/model/cwd, not the source journal's old header.
    pub meta: Meta,
    pub provenance: ForkProvenance,
}

pub struct Forked {
    pub writer: Box<dyn SessionWriter>,
    /// Canonical replay, with exactly the same transient-field loss as reopening.
    pub loaded: Loaded,
    pub metadata: ForkMetadata,
}

/// Publication succeeded, but directory durability or catalog/writer adoption
/// failed. The complete destination must be inspected/reopened, never deleted or
/// retried under another identity. The error chain retains the underlying cause.
#[derive(Debug)]
pub struct ForkPublished {
    pub destination: PathBuf,
    pub cause: anyhow::Error,
}

impl fmt::Display for ForkPublished {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "fork published at {}; recovery required: {:#}",
            self.destination.display(),
            self.cause
        )
    }
}

impl std::error::Error for ForkPublished {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// Read a fork's initial effective settings and durable lineage. Ordinary
/// sessions have no sidecar and return `None`. A malformed or conflicting
/// sidecar is an error, not permission to forget an idempotency association.
pub fn fork_metadata(path: &Path) -> Result<Option<ForkMetadata>> {
    let destination = destination_path(path)?;
    let sidecar = metadata_path(&destination);
    match fingerprint(&sidecar) {
        Ok(_) => {}
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    }
    let metadata: ForkMetadata = serde_json::from_reader(std::fs::File::open(&sidecar)?)
        .with_context(|| format!("read fork metadata {}", sidecar.display()))?;
    ensure!(
        metadata.version == VERSION,
        "unsupported fork metadata version"
    );
    ensure!(
        metadata.destination == destination,
        "fork metadata belongs to a different destination"
    );
    Ok(Some(metadata))
}

/// Persist an owned published prefix, never reading or leasing its source.
///
/// Both files are prepared and synced in a private subdirectory outside catalog
/// discovery. The sidecar reserves the identity with NoClobber first; only then
/// is the complete, validated journal installed with NoClobber. Registration via
/// the supplied backend happens after that publication, so it can never observe
/// a header-only fork. Replay repairs belong to the caller's fresh destination
/// agent, with the returned writer attached, before the host marks it ready.
///
/// Errors before journal publication leave no discoverable destination owned by
/// this call. [`ForkPublished`] identifies failures after publication explicitly.
pub fn fork(
    store: &dyn SessionStore,
    destination: &Path,
    meta: &Meta,
    records: &[SessionRecord],
    provenance: &ForkProvenance,
) -> Result<Forked> {
    fork_with_prepublication(store, destination, meta, records, provenance, || Ok(()))
}

/// Like [`fork`], with a cancellation/admission gate immediately before the
/// first public sidecar write. All staging and validation have completed; an
/// error removes only unpublished staging and leaves no destination sidecar or
/// journal. A host may atomically change Pending to Publishing here, refusing
/// publication if cancellation already won. Once the callback succeeds, this
/// synchronous operation may finish publication even if its awaiter is dropped;
/// recover any published identity rather than deleting it.
pub fn fork_with_prepublication(
    store: &dyn SessionStore,
    destination: &Path,
    meta: &Meta,
    records: &[SessionRecord],
    provenance: &ForkProvenance,
    before_publish: impl FnOnce() -> Result<()>,
) -> Result<Forked> {
    ensure!(
        provenance.record_count == records.len(),
        "fork cutoff does not match supplied logical records"
    );
    for record in records {
        if let SessionRecord::Plugin(record) = record {
            record.validate()?;
        }
    }
    let destination = absolute(destination)?;
    path_text(&destination)?;
    private_dir(
        destination
            .parent()
            .context("fork destination has no parent")?,
    )?;
    let destination = destination_path(&destination)?;
    let parent = destination
        .parent()
        .context("fork destination has no parent")?;
    let sidecar = metadata_path(&destination);
    ensure_missing(&destination)?;
    ensure_missing(&sidecar)?;

    // Only immediate *.jsonl children are discovered by either backend. A
    // private directory also prevents external-path registration from exposing
    // a temporary journal, and RAII removes only our unpublished artifacts.
    let mut staging_builder = Builder::new();
    staging_builder.prefix(".bruh-fork-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staging_builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let staging = staging_builder.tempdir_in(parent)?;
    let temporary = NamedTempFile::new_in(staging.path())?;
    // Published, this becomes the destination's lease, which must end even if
    // adopting it fails.
    let staging_lease = Leased::take(temporary.as_file().try_clone()?)?;
    let mut journal = Journal::create(temporary.as_file().try_clone()?, meta)?;
    journal.append_each(records)?;
    let boundary = bruh_core::durable::Durable::copy_boundary(records);
    journal.append_each(boundary.as_slice())?;
    journal.sync()?;
    temporary.as_file().sync_all()?;
    // Use the shared decoder, not a clone of live Items: validation and skipped
    // image/presentation fields must agree on the first fork and its reopening.
    let normalized = load(temporary.path())?;
    ensure!(
        normalized.records.len() == records.len() + usize::from(boundary.is_some()),
        "fork codec changed the logical cutoff"
    );
    drop(normalized);
    let metadata = ForkMetadata {
        version: VERSION,
        destination: destination.clone(),
        created_at_ms: u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?,
        meta: meta.clone(),
        provenance: provenance.clone(),
    };
    let mut metadata_file = NamedTempFile::new_in(staging.path())?;
    serde_json::to_writer(&mut metadata_file, &metadata)?;
    metadata_file.write_all(b"\n")?;
    metadata_file.as_file().sync_all()?;
    sync_dir(staging.path())?;
    before_publish()?;

    // A collision cannot overwrite either a journal or its settings/lineage.
    // Install settings before discovery; a crash here can leave an orphaned
    // sidecar reservation, but never a discoverable header-only fork.
    let installed_metadata = metadata_file
        .persist_noclobber(&sidecar)
        .context("reserve fork metadata (existing files are never overwritten)")?;
    if let Err(error) = sync_dir(parent) {
        remove_reserved_metadata(&sidecar, &installed_metadata);
        return Err(error).context("sync reserved fork metadata");
    }
    let installed = match temporary.persist_noclobber(&destination) {
        Ok(file) => file,
        Err(error) => {
            remove_reserved_metadata(&sidecar, &installed_metadata);
            return Err(error)
                .context("publish fork journal (existing files are never overwritten)");
        }
    };
    // From here on the destination exists and cannot be rolled back. In
    // particular a catalog error is recoverable publication, not a failed copy.
    let adopt = (|| -> Result<Forked> {
        #[cfg(test)]
        crate::reach("fork published")?;
        sync_dir(parent).context("sync published fork directory")?;
        // The source was never leased. Release only this destination's staging
        // lease and descriptors before the backend takes its normal writer lease.
        drop(staging_lease);
        drop(journal);
        drop(installed);
        let (writer, loaded) = store
            .open_and_load(&destination)
            .context("adopt complete fork into the session catalog")?;
        Ok(Forked {
            writer,
            loaded,
            metadata,
        })
    })();
    adopt.map_err(|cause| ForkPublished { destination, cause }.into())
}

fn destination_path(path: &Path) -> Result<PathBuf> {
    let path = absolute(path)?;
    let parent = path.parent().context("fork destination has no parent")?;
    let name = path
        .file_name()
        .context("fork destination has no filename")?;
    let destination = parent.canonicalize()?.join(name);
    path_text(&destination)?;
    Ok(destination)
}

fn metadata_path(path: &Path) -> PathBuf {
    path.with_extension("fork.json")
}

fn ensure_missing(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => anyhow::bail!("fork destination already exists: {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn remove_reserved_metadata(path: &Path, owned: &std::fs::File) {
    // Do not delete another creator's reservation, including after replacement.
    let ours = owned
        .metadata()
        .map_err(anyhow::Error::from)
        .and_then(crate::fingerprint_metadata);
    if let (Ok(ours), Ok(current)) = (ours, fingerprint(path))
        && ours.identity == current.identity
    {
        let _ = std::fs::remove_file(path);
        if let Some(parent) = path.parent() {
            let _ = sync_dir(parent);
        }
    }
}

#[cfg(test)]
mod tests;
