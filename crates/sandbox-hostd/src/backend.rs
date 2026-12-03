//! What the host engine needs from storage, images and the runtimes, as
//! traits: [`crate::host::Host`] drives the real [`Storage`], [`Images`],
//! [`Runtime`] (runsc) and [`Firecracker`] (which need root, Btrfs, runsc or
//! KVM), and its unit tests drive in-memory fakes through the same code paths.

use crate::firecracker::Firecracker;
use crate::images::{BaseImage, Images, ResolvedImage};
use crate::network::{Attachment, Link};
use crate::runtime::{Runtime, RuntimeHandle, RuntimeResources};
use crate::storage::{Checkpoint, Storage, WorkingSet};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// [`Storage`]: working sets, checkpoints and clones.
pub trait StorageOps: Send + Sync {
    fn check(&self) -> BoxFuture<'_, ()>;
    fn create_working<'a>(
        &'a self,
        id: &'a str,
        base: &'a Path,
        base_uuid: &'a str,
    ) -> BoxFuture<'a, WorkingSet>;
    fn reopen_working<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, WorkingSet>;
    fn discover_working<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Option<WorkingSet>>;
    fn discover_checkpoint<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Option<Checkpoint>>;
    fn checkpoint<'a>(&'a self, working: &'a WorkingSet, id: &'a str) -> BoxFuture<'a, Checkpoint>;
    fn clone_checkpoint<'a>(
        &'a self,
        source: &'a Checkpoint,
        id: &'a str,
    ) -> BoxFuture<'a, WorkingSet>;
    fn delete_working<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, ()>;
    fn delete_checkpoint<'a>(&'a self, checkpoint: &'a Checkpoint) -> BoxFuture<'a, ()>;
    fn working_ids(&self) -> BoxFuture<'_, Vec<String>>;
    fn sweep_staging(&self) -> BoxFuture<'_, ()>;
    fn rootfs<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, PathBuf>;
    /// Existing Firecracker disk capacity, checked from metadata only.
    fn working_disk_bytes<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, u64>;
    fn checkpoint_disk_bytes<'a>(&'a self, checkpoint: &'a Checkpoint) -> BoxFuture<'a, u64>;
}

/// [`Images`]: resolution and read-only bases.
pub trait ImageOps: Send + Sync {
    fn check(&self) -> BoxFuture<'_, ()>;
    fn resolve<'a>(&'a self, reference: &'a str, platform: &'a str)
    -> BoxFuture<'a, ResolvedImage>;
    fn materialize<'a>(&'a self, resolved: &'a ResolvedImage) -> BoxFuture<'a, BaseImage>;
}

/// Which runtime a sandbox runs under: the host config's `runtime`, a spec's
/// `runtime` (`pb::Runtime`), a record's effective one. Named as users see
/// them: `gvisor` is implemented by runsc (`"runsc"` is accepted in the host
/// config too).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeKind {
    /// gVisor, under runsc.
    #[default]
    #[serde(alias = "runsc")]
    Gvisor,
    /// A Firecracker microVM with its own Linux kernel.
    Firecracker,
}

impl RuntimeKind {
    pub const ALL: [Self; 2] = [Self::Gvisor, Self::Firecracker];

    pub fn name(self) -> &'static str {
        match self {
            Self::Gvisor => "gvisor",
            Self::Firecracker => "firecracker",
        }
    }

    pub fn to_pb(self) -> bruh_sandbox_api::pb::Runtime {
        use bruh_sandbox_api::pb::Runtime;
        match self {
            Self::Gvisor => Runtime::RUNTIME_GVISOR,
            Self::Firecracker => Runtime::RUNTIME_FIRECRACKER,
        }
    }

    /// `Ok(None)` for `RUNTIME_UNSPECIFIED`, an error for an unknown value.
    pub fn from_pb(value: i32) -> Result<Option<Self>> {
        use bruh_sandbox_api::pb::Runtime;
        match <Runtime as buffa::Enumeration>::from_i32(value) {
            Some(Runtime::RUNTIME_UNSPECIFIED) => Ok(None),
            Some(Runtime::RUNTIME_GVISOR) => Ok(Some(Self::Gvisor)),
            Some(Runtime::RUNTIME_FIRECRACKER) => Ok(Some(Self::Firecracker)),
            None => anyhow::bail!("unknown runtime {value}"),
        }
    }
}

/// The runtimes a host offers.
#[derive(Clone, Default)]
pub struct Runtimes {
    pub runsc: Option<Arc<dyn RuntimeOps>>,
    pub firecracker: Option<Arc<dyn RuntimeOps>>,
}

impl Runtimes {
    pub fn get(&self, kind: RuntimeKind) -> Option<&Arc<dyn RuntimeOps>> {
        match kind {
            RuntimeKind::Gvisor => self.runsc.as_ref(),
            RuntimeKind::Firecracker => self.firecracker.as_ref(),
        }
    }

    pub fn offered(&self) -> Vec<RuntimeKind> {
        RuntimeKind::ALL
            .into_iter()
            .filter(|kind| self.get(*kind).is_some())
            .collect()
    }
}

/// Authoritative observation of one exact, never-reused runtime incarnation.
/// `Absent` proves that its owned writer is gone; a failed probe, a dead guest
/// transport or stale runtime bookkeeping can never establish absence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeObservation {
    Running,
    Paused,
    Absent,
    Unknown { reason: String },
    IdentityMismatch { reason: String },
}

impl RuntimeObservation {
    pub(crate) fn failed(error: anyhow::Error) -> Self {
        let reason = format!("{error:#}");
        if error.downcast_ref::<IdentityMismatch>().is_some() {
            Self::IdentityMismatch { reason }
        } else {
            Self::Unknown { reason }
        }
    }
}

/// An owned lifecycle process exited. This is only a resync hint: its cgroup
/// may still contain writers. Consumers match the incarnation, then observe
/// again, and periodically resync to recover lagged or missed notifications.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeExit {
    pub incarnation: String,
}

/// Typed ownership failure, kept distinct from permissions and probe errors.
#[derive(Debug)]
pub(crate) struct IdentityMismatch(pub String);

impl std::fmt::Display for IdentityMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for IdentityMismatch {}

/// A runtime: runsc or Firecracker incarnations.
pub trait RuntimeOps: Send + Sync {
    fn check(&self) -> BoxFuture<'_, ()>;
    /// For `GetHost`: the runtime and its version.
    fn version(&self) -> String;
    fn observe<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, RuntimeObservation> {
        Box::pin(async {
            Ok(RuntimeObservation::Unknown {
                reason: "runtime observation is not implemented".into(),
            })
        })
    }
    fn subscribe_exits(&self) -> Option<tokio::sync::broadcast::Receiver<RuntimeExit>> {
        None
    }
    /// What kind of bridge port a FULL incarnation needs.
    fn link(&self) -> Link {
        Link::Veth
    }
    /// Whether working sets start from a runtime-specific base derived once
    /// from each image base ([`RuntimeOps::prepare_base`]) instead of the
    /// image base itself.
    fn needs_base(&self) -> bool {
        false
    }
    /// Turns a writable snapshot of an image base (its `rootfs`) into this
    /// runtime's base, before it is sealed read-only.
    fn prepare_base<'a>(
        &'a self,
        _rootfs: &'a Path,
        _disk_bytes: Option<u64>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    /// Before a live snapshot of a running incarnation: flush and freeze its
    /// filesystem. `false`: the runtime cannot, and the host flushes with a
    /// guest `sync` instead. Every `true` is followed by `unquiesce`.
    fn quiesce<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn unquiesce<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn launch<'a>(
        &'a self,
        incarnation: &'a str,
        rootfs: &'a Path,
        resources: &'a RuntimeResources,
        image_env: &'a [String],
        network: Option<&'a Attachment>,
        docker: Option<u64>,
    ) -> BoxFuture<'a, RuntimeHandle>;
    fn pause<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()>;
    fn resume<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()>;
    fn recover_pause<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()>;
    fn stop<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()>;
    fn delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()>;
    /// Whether `save_memory` and `restore` work.
    fn supports_memory(&self) -> bool {
        false
    }
    /// Saves a held (drained) incarnation's memory and device state into its
    /// working set, then ends it without letting the guest run again (the
    /// disk must stay what the memory knows). The caller `delete`s it.
    fn save_memory<'a>(&'a self, _id: &'a str, _rootfs: &'a Path) -> BoxFuture<'a, ()> {
        Box::pin(async { anyhow::bail!("this runtime cannot save memory") })
    }
    /// `launch`, resuming the memory a working set holds (`save_memory`'s)
    /// instead of booting; the guest is told its new identity. It is still
    /// held with the token it was saved with.
    #[allow(clippy::too_many_arguments)]
    fn restore<'a>(
        &'a self,
        _incarnation: &'a str,
        _rootfs: &'a Path,
        _resources: &'a RuntimeResources,
        _image_env: &'a [String],
        _network: Option<&'a Attachment>,
        _docker: Option<u64>,
    ) -> BoxFuture<'a, RuntimeHandle> {
        Box::pin(async { anyhow::bail!("this runtime cannot restore memory") })
    }
    /// Non-blocking Firecracker VMM state and cached balloon reading for `Top`.
    fn firecracker_top(&self, _id: &str) -> Option<bruh_sandbox_api::pb::FirecrackerTop> {
        None
    }
}

impl StorageOps for Storage {
    fn check(&self) -> BoxFuture<'_, ()> {
        Box::pin(Storage::check(self))
    }
    fn create_working<'a>(
        &'a self,
        id: &'a str,
        base: &'a Path,
        base_uuid: &'a str,
    ) -> BoxFuture<'a, WorkingSet> {
        Box::pin(Storage::create_working(self, id, base, base_uuid))
    }
    fn reopen_working<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, WorkingSet> {
        Box::pin(Storage::reopen_working(self, working))
    }
    fn discover_working<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Option<WorkingSet>> {
        Box::pin(Storage::discover_working(self, id))
    }
    fn discover_checkpoint<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Option<Checkpoint>> {
        Box::pin(Storage::discover_checkpoint(self, id))
    }
    fn checkpoint<'a>(&'a self, working: &'a WorkingSet, id: &'a str) -> BoxFuture<'a, Checkpoint> {
        Box::pin(Storage::checkpoint(self, working, id))
    }
    fn clone_checkpoint<'a>(
        &'a self,
        source: &'a Checkpoint,
        id: &'a str,
    ) -> BoxFuture<'a, WorkingSet> {
        Box::pin(Storage::clone_checkpoint(self, source, id))
    }
    fn delete_working<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, ()> {
        Box::pin(Storage::delete_working(self, working))
    }
    fn delete_checkpoint<'a>(&'a self, checkpoint: &'a Checkpoint) -> BoxFuture<'a, ()> {
        Box::pin(Storage::delete_checkpoint(self, checkpoint))
    }
    fn working_ids(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(Storage::working_ids(self))
    }
    fn sweep_staging(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move { Storage::sweep_staging(self).await.map(drop) })
    }
    fn rootfs<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, PathBuf> {
        Box::pin(Storage::rootfs(self, working))
    }
    fn working_disk_bytes<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, u64> {
        Box::pin(Storage::working_disk_bytes(self, working))
    }
    fn checkpoint_disk_bytes<'a>(&'a self, checkpoint: &'a Checkpoint) -> BoxFuture<'a, u64> {
        Box::pin(Storage::checkpoint_disk_bytes(self, checkpoint))
    }
}

impl ImageOps for Images {
    fn check(&self) -> BoxFuture<'_, ()> {
        Box::pin(Images::check(self))
    }
    fn resolve<'a>(
        &'a self,
        reference: &'a str,
        platform: &'a str,
    ) -> BoxFuture<'a, ResolvedImage> {
        Box::pin(Images::resolve(self, reference, platform))
    }
    fn materialize<'a>(&'a self, resolved: &'a ResolvedImage) -> BoxFuture<'a, BaseImage> {
        Box::pin(Images::materialize(self, resolved))
    }
}

impl RuntimeOps for Runtime {
    fn check(&self) -> BoxFuture<'_, ()> {
        Box::pin(Runtime::check(self))
    }
    fn version(&self) -> String {
        format!("runsc {}", crate::runtime::RUNSC_VERSION)
    }
    fn observe<'a>(&'a self, id: &'a str) -> BoxFuture<'a, RuntimeObservation> {
        Box::pin(Runtime::observe(self, id))
    }
    fn subscribe_exits(&self) -> Option<tokio::sync::broadcast::Receiver<RuntimeExit>> {
        Some(Runtime::subscribe_exits(self))
    }
    fn launch<'a>(
        &'a self,
        incarnation: &'a str,
        rootfs: &'a Path,
        resources: &'a RuntimeResources,
        image_env: &'a [String],
        network: Option<&'a Attachment>,
        docker: Option<u64>,
    ) -> BoxFuture<'a, RuntimeHandle> {
        Box::pin(Runtime::launch(
            self,
            incarnation,
            rootfs,
            resources,
            image_env,
            network,
            docker,
        ))
    }
    fn pause<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Runtime::pause(self, id))
    }
    fn resume<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Runtime::resume(self, id))
    }
    fn recover_pause<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Runtime::recover_pause(self, id))
    }
    fn stop<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move { Runtime::stop(self, id).await.map(drop) })
    }
    fn delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Runtime::delete(self, id))
    }
}

impl RuntimeOps for Firecracker {
    fn check(&self) -> BoxFuture<'_, ()> {
        Box::pin(Firecracker::check(self))
    }
    fn version(&self) -> String {
        Firecracker::version(self).unwrap_or_else(|| "firecracker".into())
    }
    fn observe<'a>(&'a self, id: &'a str) -> BoxFuture<'a, RuntimeObservation> {
        Box::pin(Firecracker::observe(self, id))
    }
    fn subscribe_exits(&self) -> Option<tokio::sync::broadcast::Receiver<RuntimeExit>> {
        Some(Firecracker::subscribe_exits(self))
    }
    fn link(&self) -> Link {
        Link::Tap {
            uid: self.config().uid,
            gid: self.config().gid,
        }
    }
    fn needs_base(&self) -> bool {
        true
    }
    fn prepare_base<'a>(&'a self, rootfs: &'a Path, disk_bytes: Option<u64>) -> BoxFuture<'a, ()> {
        Box::pin(Firecracker::build_disk(self, rootfs, disk_bytes))
    }
    fn quiesce<'a>(&'a self, id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move { Firecracker::freeze(self, id).await.map(|()| true) })
    }
    fn unquiesce<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Firecracker::thaw(self, id))
    }
    fn launch<'a>(
        &'a self,
        incarnation: &'a str,
        rootfs: &'a Path,
        resources: &'a RuntimeResources,
        image_env: &'a [String],
        network: Option<&'a Attachment>,
        docker: Option<u64>,
    ) -> BoxFuture<'a, RuntimeHandle> {
        Box::pin(Firecracker::launch(
            self,
            incarnation,
            rootfs,
            resources,
            image_env,
            network,
            docker,
        ))
    }
    fn supports_memory(&self) -> bool {
        true
    }
    fn firecracker_top(&self, id: &str) -> Option<bruh_sandbox_api::pb::FirecrackerTop> {
        Firecracker::firecracker_top(self, id)
    }
    fn save_memory<'a>(&'a self, id: &'a str, rootfs: &'a Path) -> BoxFuture<'a, ()> {
        Box::pin(Firecracker::save_memory(self, id, rootfs))
    }
    fn restore<'a>(
        &'a self,
        incarnation: &'a str,
        rootfs: &'a Path,
        resources: &'a RuntimeResources,
        image_env: &'a [String],
        network: Option<&'a Attachment>,
        docker: Option<u64>,
    ) -> BoxFuture<'a, RuntimeHandle> {
        Box::pin(Firecracker::boot(
            self,
            incarnation,
            rootfs,
            resources,
            image_env,
            network,
            docker,
            true,
        ))
    }
    fn pause<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Firecracker::pause(self, id))
    }
    fn resume<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Firecracker::resume(self, id))
    }
    fn recover_pause<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Firecracker::recover_pause(self, id))
    }
    fn stop<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Firecracker::stop(self, id))
    }
    fn delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Firecracker::delete(self, id))
    }
}
