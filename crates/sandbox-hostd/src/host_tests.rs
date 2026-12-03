//! The engine against in-memory storage, images, runtime and guest (and the
//! network's tool model): no root, Btrfs or runsc. Each test drives the
//! public operations the service calls, so a gate or teardown that moves or
//! disappears fails here.
use super::*;
#[path = "controller_catalog_host_tests.rs"]
mod controller_catalog_tests;
#[path = "controller_compat_host_tests.rs"]
mod controller_compat_tests;
#[path = "controller_diagnostics_host_tests.rs"]
mod controller_diagnostics_tests;
#[path = "controller_hold_host_tests.rs"]
mod controller_hold_tests;
#[path = "controller_progress_host_tests.rs"]
mod controller_progress_tests;
#[path = "controller_reopen_host_tests.rs"]
mod controller_reopen_tests;
#[path = "controller_teardown_host_tests.rs"]
mod controller_teardown_tests;
#[path = "controller_host_tests.rs"]
mod controller_tests;
#[path = "disk_host_tests.rs"]
mod disk_tests;
#[path = "names_host_tests.rs"]
mod names_tests;
#[path = "resource_host_tests.rs"]
mod resource_pool_tests;
use crate::backend::{BoxFuture, RuntimeExit, RuntimeObservation};
use crate::guest::tests::{Fake, fake_gates, image};
use crate::images::{BaseImage, ResolvedImage};
use crate::network::Attachment;
use crate::runtime::{RuntimeHandle, RuntimeResources};
use crate::storage::{Checkpoint, WorkingSet};
use std::collections::{BTreeSet, VecDeque};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{Semaphore, broadcast};

const A: &str = "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a";
const B: &str = "702a0f9b-2b17-4fe7-a24c-960667d80385";
const IMAGE: &str = "docker.io/library/ubuntu:24.04";
const RESOLVER: std::net::Ipv4Addr = std::net::Ipv4Addr::new(192, 168, 1, 1);

fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Clone, Debug)]
enum CheckpointDiscovery {
    Actual,
    Payload(Checkpoint),
    Absent,
    Error(std::io::ErrorKind),
    Errno(i32),
}

#[derive(Default)]
struct FakeStorage {
    working: StdMutex<BTreeMap<String, WorkingSet>>,
    damaged_working: StdMutex<BTreeSet<String>>,
    working_delete_attempts: StdMutex<Vec<WorkingSet>>,
    checkpoints: StdMutex<BTreeMap<String, Checkpoint>>,
    disks: Arc<StdMutex<BTreeMap<String, u64>>>,
    markers: StdMutex<BTreeMap<String, BTreeMap<String, String>>>,
    checkpoint_markers: StdMutex<BTreeMap<String, BTreeMap<String, String>>>,
    calls: StdMutex<Vec<String>>,
    fail_checkpoint: AtomicBool,
    fail_checkpoint_after_write: AtomicBool,
    fail_delete_working: AtomicBool,
    fail_delete_checkpoint: AtomicBool,
    fail_delete_checkpoint_after_remove: AtomicBool,
    fail_clone_checkpoint: AtomicBool,
    fail_discover_working: StdMutex<BTreeSet<String>>,
    checkpoint_discovery: StdMutex<BTreeMap<String, VecDeque<CheckpointDiscovery>>>,
    strict_checkpoint_delete: AtomicBool,
    checkpoint_before: StdMutex<Option<Arc<FakeBoundary>>>,
    checkpoint_after: StdMutex<Option<Arc<FakeBoundary>>>,
    delete_working_before: StdMutex<Option<Arc<FakeBoundary>>>,
    delete_working_after: StdMutex<Option<Arc<FakeBoundary>>>,
    clone_before: StdMutex<Option<Arc<FakeBoundary>>>,
    clone_after: StdMutex<Option<Arc<FakeBoundary>>>,
    working_disk_boundary: StdMutex<Option<Arc<FakeBoundary>>>,
    checkpoint_disk_boundary: StdMutex<Option<Arc<FakeBoundary>>>,
    rootfs_boundary: StdMutex<Option<Arc<FakeBoundary>>>,
}

impl FakeStorage {
    fn add_working(&self, id: &str) -> WorkingSet {
        let working = WorkingSet {
            id: id.into(),
            uuid: new_uuid(),
        };
        self.working
            .lock()
            .unwrap()
            .insert(id.into(), working.clone());
        self.markers
            .lock()
            .unwrap()
            .insert(id.into(), BTreeMap::new());
        self.calls
            .lock()
            .unwrap()
            .push(format!("create_working {id}"));
        working
    }
    fn has_checkpoint(&self, id: &str) -> bool {
        self.checkpoints.lock().unwrap().contains_key(id)
    }
    fn write_marker(&self, working: &WorkingSet, key: &str, value: &str) {
        assert_eq!(self.working.lock().unwrap()[&working.id].uuid, working.uuid);
        self.markers
            .lock()
            .unwrap()
            .get_mut(&working.id)
            .unwrap()
            .insert(key.into(), value.into());
    }
    fn marker(&self, working: &WorkingSet, key: &str) -> Option<String> {
        self.markers
            .lock()
            .unwrap()
            .get(&working.id)?
            .get(key)
            .cloned()
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl StorageOps for FakeStorage {
    fn check(&self) -> BoxFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn create_working<'a>(
        &'a self,
        id: &'a str,
        _: &'a Path,
        _: &'a str,
    ) -> BoxFuture<'a, WorkingSet> {
        Box::pin(async move { Ok(self.add_working(id)) })
    }
    fn reopen_working<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, WorkingSet> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(format!("reopen_working {}", working.id));
            let known = self
                .working
                .lock()
                .unwrap()
                .get(&working.id)
                .cloned()
                .context("no such working set")?;
            ensure!(known.uuid == working.uuid, "working set identity mismatch");
            ensure!(
                !self.damaged_working.lock().unwrap().contains(&working.id),
                "working set content verification failed"
            );
            Ok(known)
        })
    }
    fn discover_working<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Option<WorkingSet>> {
        Box::pin(async move {
            ensure!(
                !self.fail_discover_working.lock().unwrap().contains(id),
                "working set discovery failed for {id}"
            );
            Ok(self.working.lock().unwrap().get(id).cloned())
        })
    }
    fn discover_checkpoint<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Option<Checkpoint>> {
        Box::pin(async move {
            let scripted = self
                .checkpoint_discovery
                .lock()
                .unwrap()
                .get_mut(id)
                .and_then(VecDeque::pop_front);
            match scripted {
                None | Some(CheckpointDiscovery::Actual) => {
                    Ok(self.checkpoints.lock().unwrap().get(id).cloned())
                }
                Some(CheckpointDiscovery::Payload(payload)) => Ok(Some(payload)),
                Some(CheckpointDiscovery::Absent) => Ok(None),
                Some(CheckpointDiscovery::Error(kind)) => {
                    Err(std::io::Error::new(kind, "checkpoint discovery failed").into())
                }
                Some(CheckpointDiscovery::Errno(errno)) => {
                    Err(std::io::Error::from_raw_os_error(errno).into())
                }
            }
        })
    }
    fn checkpoint<'a>(&'a self, working: &'a WorkingSet, id: &'a str) -> BoxFuture<'a, Checkpoint> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(format!("checkpoint {} {id}", working.id));
            at_boundary(&self.checkpoint_before).await;
            ensure!(
                !self.fail_checkpoint.load(Ordering::SeqCst),
                "checkpoint failed before write"
            );
            ensure!(
                self.working.lock().unwrap().contains_key(&working.id),
                "no such working set"
            );
            let checkpoint = Checkpoint {
                id: id.into(),
                uuid: new_uuid(),
                filesystem_profile: crate::storage::FILESYSTEM_PROFILE.into(),
            };
            self.checkpoints
                .lock()
                .unwrap()
                .insert(id.into(), checkpoint.clone());
            self.checkpoint_markers
                .lock()
                .unwrap()
                .insert(id.into(), self.markers.lock().unwrap()[&working.id].clone());
            {
                let mut disks = self.disks.lock().unwrap();
                if let Some(size) = disks.get(&working.id).copied() {
                    disks.insert(id.into(), size);
                }
            }
            at_boundary(&self.checkpoint_after).await;
            ensure!(
                !self.fail_checkpoint_after_write.load(Ordering::SeqCst),
                "checkpoint failed after write"
            );
            Ok(checkpoint)
        })
    }
    fn clone_checkpoint<'a>(
        &'a self,
        source: &'a Checkpoint,
        id: &'a str,
    ) -> BoxFuture<'a, WorkingSet> {
        Box::pin(async move {
            at_boundary(&self.clone_before).await;
            ensure!(
                !self.fail_clone_checkpoint.load(Ordering::SeqCst),
                "checkpoint clone failed before write"
            );
            ensure!(self.has_checkpoint(&source.id), "no such checkpoint");
            self.calls
                .lock()
                .unwrap()
                .push(format!("clone_checkpoint {} {id}", source.id));
            {
                let mut disks = self.disks.lock().unwrap();
                if let Some(size) = disks.get(&source.id).copied() {
                    disks.insert(id.into(), size);
                }
            }
            let working = self.add_working(id);
            let markers = self
                .checkpoint_markers
                .lock()
                .unwrap()
                .get(&source.id)
                .cloned()
                .unwrap_or_default();
            self.markers.lock().unwrap().insert(id.into(), markers);
            at_boundary(&self.clone_after).await;
            Ok(working)
        })
    }
    fn delete_working<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(format!("delete_working {}", working.id));
            self.working_delete_attempts
                .lock()
                .unwrap()
                .push(working.clone());
            at_boundary(&self.delete_working_before).await;
            ensure!(
                !self.fail_delete_working.load(Ordering::SeqCst),
                "working set teardown failed"
            );
            self.working.lock().unwrap().remove(&working.id);
            self.damaged_working.lock().unwrap().remove(&working.id);
            self.markers.lock().unwrap().remove(&working.id);
            self.disks.lock().unwrap().remove(&working.id);
            at_boundary(&self.delete_working_after).await;
            Ok(())
        })
    }
    fn delete_checkpoint<'a>(&'a self, checkpoint: &'a Checkpoint) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(format!("delete_checkpoint {}", checkpoint.id));
            ensure!(
                !self.fail_delete_checkpoint.load(Ordering::SeqCst),
                "checkpoint teardown failed"
            );
            if self.strict_checkpoint_delete.load(Ordering::SeqCst)
                && !self.has_checkpoint(&checkpoint.id)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "checkpoint payload is absent",
                )
                .into());
            }
            if let Some(actual) = self
                .checkpoints
                .lock()
                .unwrap()
                .get(&checkpoint.id)
                .cloned()
            {
                ensure!(
                    actual.uuid == checkpoint.uuid
                        && actual.filesystem_profile == checkpoint.filesystem_profile,
                    "fake checkpoint identity changed before deletion"
                );
            }
            self.checkpoints.lock().unwrap().remove(&checkpoint.id);
            self.checkpoint_markers
                .lock()
                .unwrap()
                .remove(&checkpoint.id);
            self.disks.lock().unwrap().remove(&checkpoint.id);
            if self
                .fail_delete_checkpoint_after_remove
                .load(Ordering::SeqCst)
            {
                return Err(std::io::Error::other(
                    "checkpoint deleted but completion reply failed",
                )
                .into());
            }
            Ok(())
        })
    }
    fn working_ids(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async { Ok(self.working.lock().unwrap().keys().cloned().collect()) })
    }
    fn sweep_staging(&self) -> BoxFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn rootfs<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, PathBuf> {
        Box::pin(async move {
            let rootfs = PathBuf::from("/fake/working").join(&working.id);
            at_boundary(&self.rootfs_boundary).await;
            Ok(rootfs)
        })
    }
    fn working_disk_bytes<'a>(&'a self, working: &'a WorkingSet) -> BoxFuture<'a, u64> {
        Box::pin(async move {
            let size = self.disks.lock().unwrap().get(&working.id).copied();
            at_boundary(&self.working_disk_boundary).await;
            size.context("missing fake working disk")
        })
    }
    fn checkpoint_disk_bytes<'a>(&'a self, checkpoint: &'a Checkpoint) -> BoxFuture<'a, u64> {
        Box::pin(async move {
            let size = self.disks.lock().unwrap().get(&checkpoint.id).copied();
            at_boundary(&self.checkpoint_disk_boundary).await;
            size.context("missing fake checkpoint disk")
        })
    }
}

/// Every image resolves to the same base, which has bash, dockerd and
/// iptables.
struct FakeImages {
    base: BaseImage,
    resolved: StdMutex<Vec<String>>,
    resolve_boundary: StdMutex<Option<Arc<FakeBoundary>>>,
}

impl FakeImages {
    fn new(root: &Path) -> Self {
        let rootfs = root.join("base/bundle/rootfs");
        for tool in ["usr/bin/bash", "usr/bin/dockerd", "usr/sbin/iptables"] {
            let path = rootfs.join(tool);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"").unwrap();
        }
        Self {
            base: BaseImage {
                id: "base".into(),
                rootfs,
                uuid: new_uuid(),
                materialization_profile: crate::images::MATERIALIZATION_PROFILE.into(),
                oci_manifest_digest: format!("sha256:{}", "c".repeat(64)),
                unpacker_version: "fake".into(),
                resolved: image(),
            },
            resolved: StdMutex::default(),
            resolve_boundary: StdMutex::default(),
        }
    }
    fn resolved(&self) -> Vec<String> {
        self.resolved.lock().unwrap().clone()
    }
}

impl ImageOps for FakeImages {
    fn check(&self) -> BoxFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn resolve<'a>(&'a self, reference: &'a str, _: &'a str) -> BoxFuture<'a, ResolvedImage> {
        Box::pin(async move {
            self.resolved.lock().unwrap().push(reference.into());
            at_boundary(&self.resolve_boundary).await;
            Ok(self.base.resolved.clone())
        })
    }
    fn materialize<'a>(&'a self, _: &'a ResolvedImage) -> BoxFuture<'a, BaseImage> {
        Box::pin(async move { Ok(self.base.clone()) })
    }
}

/// Bound test synchronization as well as production-facing fake operations:
/// a pass that exits before its expected boundary must fail, never hang a suite.
pub(crate) async fn bounded<T>(label: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

async fn at_boundary(slot: &StdMutex<Option<Arc<FakeBoundary>>>) {
    let boundary = slot.lock().unwrap().take();
    if let Some(boundary) = boundary {
        boundary.wait().await;
    }
}

/// A deterministic primitive boundary: the test waits until an operation
/// has entered, mutates durable intent or runtime state, then releases it.
pub(crate) struct FakeBoundary {
    entered: Semaphore,
    released: Semaphore,
}

impl FakeBoundary {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Semaphore::new(0),
            released: Semaphore::new(0),
        })
    }
    async fn wait(&self) {
        self.entered.add_permits(1);
        bounded("fake primitive release", self.released.acquire())
            .await
            .unwrap()
            .forget();
    }
    pub(crate) async fn entered(&self) {
        bounded("fake primitive entry", self.entered.acquire())
            .await
            .unwrap()
            .forget();
    }
    pub(crate) fn release(&self) {
        self.released.add_permits(1);
    }
}

/// Live incarnations are explicit: absence, pause and teardown are not
/// inferred from a successful launch call in the past. Observation can fail
/// or be delayed independently of guest reachability.
struct FakeRuntime {
    calls: StdMutex<Vec<String>>,
    live: StdMutex<BTreeSet<String>>,
    writers: StdMutex<BTreeMap<String, String>>,
    writer_peaks: StdMutex<BTreeMap<String, usize>>,
    writer_overlaps: AtomicUsize,
    frozen: StdMutex<BTreeSet<String>>,
    observations: StdMutex<BTreeMap<String, RuntimeObservation>>,
    observation_error: StdMutex<Option<String>>,
    probes: AtomicUsize,
    exits: broadcast::Sender<RuntimeExit>,
    observe_boundary: StdMutex<Option<Arc<FakeBoundary>>>,
    launch_boundary: StdMutex<Option<Arc<FakeBoundary>>>,
    resume_boundary: StdMutex<Option<Arc<FakeBoundary>>>,
    resume_before: StdMutex<Option<Arc<FakeBoundary>>>,
    prepare_base_boundary: StdMutex<Option<Arc<FakeBoundary>>>,
    delete_after: StdMutex<Option<Arc<FakeBoundary>>>,
    fail_launch: AtomicBool,
    fail_launch_after_spawn: AtomicBool,
    fail_delete: AtomicBool,
    fail_pause: AtomicBool,
    fail_thaw: AtomicBool,
    tap: bool,
    disks: Arc<StdMutex<BTreeMap<String, u64>>>,
}

impl Default for FakeRuntime {
    fn default() -> Self {
        Self {
            calls: StdMutex::default(),
            live: StdMutex::default(),
            writers: StdMutex::default(),
            writer_peaks: StdMutex::default(),
            writer_overlaps: AtomicUsize::new(0),
            frozen: StdMutex::default(),
            observations: StdMutex::default(),
            observation_error: StdMutex::default(),
            probes: AtomicUsize::new(0),
            exits: broadcast::channel(16).0,
            observe_boundary: StdMutex::default(),
            launch_boundary: StdMutex::default(),
            resume_boundary: StdMutex::default(),
            resume_before: StdMutex::default(),
            prepare_base_boundary: StdMutex::default(),
            delete_after: StdMutex::default(),
            fail_launch: AtomicBool::new(false),
            fail_launch_after_spawn: AtomicBool::new(false),
            fail_delete: AtomicBool::new(false),
            fail_pause: AtomicBool::new(false),
            fail_thaw: AtomicBool::new(false),
            tap: false,
            disks: Arc::default(),
        }
    }
}

impl FakeRuntime {
    fn vm(disks: Arc<StdMutex<BTreeMap<String, u64>>>) -> Self {
        Self {
            tap: true,
            disks,
            ..Default::default()
        }
    }
    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn launches(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.starts_with("launch"))
            .count()
    }
    fn frozen(&self) -> BTreeSet<String> {
        self.frozen.lock().unwrap().clone()
    }
    fn live(&self) -> BTreeSet<String> {
        self.live.lock().unwrap().clone()
    }
    fn disappear(&self, incarnation: &str) {
        let mut writers = self.writers.lock().unwrap();
        writers.remove(incarnation);
        self.live.lock().unwrap().remove(incarnation);
        self.frozen.lock().unwrap().remove(incarnation);
    }
    fn writer_overlap_count(&self) -> usize {
        self.writer_overlaps.load(Ordering::SeqCst)
    }
    fn writer_peak(&self, working_id: &str) -> usize {
        self.writer_peaks
            .lock()
            .unwrap()
            .get(working_id)
            .copied()
            .unwrap_or(0)
    }
    fn exit(&self, incarnation: &str) {
        self.disappear(incarnation);
        self.emit_exit(incarnation);
    }
    fn emit_exit(&self, incarnation: &str) {
        let _ = self.exits.send(RuntimeExit {
            incarnation: incarnation.into(),
        });
    }
    fn observe_as(&self, incarnation: &str, observation: RuntimeObservation) {
        self.observations
            .lock()
            .unwrap()
            .insert(incarnation.into(), observation);
    }
    fn probe_count(&self) -> usize {
        self.probes.load(Ordering::SeqCst)
    }
}

impl RuntimeOps for FakeRuntime {
    fn observe<'a>(&'a self, id: &'a str) -> BoxFuture<'a, RuntimeObservation> {
        Box::pin(async move {
            self.probes.fetch_add(1, Ordering::SeqCst);
            let error = self.observation_error.lock().unwrap().clone();
            let observation = self
                .observations
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .unwrap_or_else(|| {
                    if !self.live.lock().unwrap().contains(id) {
                        RuntimeObservation::Absent
                    } else if self.frozen.lock().unwrap().contains(id) {
                        RuntimeObservation::Paused
                    } else {
                        RuntimeObservation::Running
                    }
                });
            let boundary = self.observe_boundary.lock().unwrap().take();
            if let Some(boundary) = boundary {
                boundary.wait().await;
            }
            if let Some(error) = error {
                anyhow::bail!(error);
            }
            Ok(observation)
        })
    }
    fn subscribe_exits(&self) -> Option<broadcast::Receiver<RuntimeExit>> {
        Some(self.exits.subscribe())
    }
    fn check(&self) -> BoxFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn version(&self) -> String {
        match self.tap {
            true => "firecracker v1.0.0-fake".into(),
            false => "runsc fake".into(),
        }
    }
    fn link(&self) -> crate::network::Link {
        match self.tap {
            true => crate::network::Link::Tap {
                uid: 61000,
                gid: 61000,
            },
            false => crate::network::Link::Veth,
        }
    }
    fn needs_base(&self) -> bool {
        self.tap
    }
    fn supports_memory(&self) -> bool {
        self.tap
    }
    fn save_memory<'a>(&'a self, id: &'a str, _rootfs: &'a Path) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.record(format!("save_memory {id}"));
            ensure!(
                self.live.lock().unwrap().contains(id),
                "cannot save absent runtime memory"
            );
            // Like the real backend, a successful save ends the incarnation;
            // a later teardown/checkpoint fault must not pretend it is live.
            self.disappear(id);
            Ok(())
        })
    }
    fn restore<'a>(
        &'a self,
        incarnation: &'a str,
        rootfs: &'a Path,
        resources: &'a RuntimeResources,
        env: &'a [String],
        network: Option<&'a Attachment>,
        docker: Option<u64>,
    ) -> BoxFuture<'a, RuntimeHandle> {
        Box::pin(async move {
            let key = rootfs.file_name().unwrap().to_string_lossy().into_owned();
            let actual = self
                .disks
                .lock()
                .unwrap()
                .get(&key)
                .copied()
                .context("missing fake restore disk")?;
            ensure!(
                resources
                    .disk_bytes
                    .is_none_or(|requested| requested == actual),
                "fake restore cannot resize a disk"
            );
            self.record(format!("restore {incarnation}"));
            self.launch(incarnation, rootfs, resources, env, network, docker)
                .await
        })
    }
    fn prepare_base<'a>(&'a self, rootfs: &'a Path, disk_bytes: Option<u64>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.record(format!("prepare_base {}", rootfs.display()));
            at_boundary(&self.prepare_base_boundary).await;
            if let Some(size) = disk_bytes {
                self.disks.lock().unwrap().insert(
                    rootfs.file_name().unwrap().to_string_lossy().into_owned(),
                    size,
                );
            }
            Ok(())
        })
    }
    fn quiesce<'a>(&'a self, id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            self.record(format!("quiesce {id}"));
            Ok(self.tap)
        })
    }
    fn unquiesce<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.record(format!("unquiesce {id}"));
            Ok(())
        })
    }
    fn launch<'a>(
        &'a self,
        incarnation: &'a str,
        rootfs: &'a Path,
        resources: &'a RuntimeResources,
        _: &'a [String],
        network: Option<&'a Attachment>,
        docker: Option<u64>,
    ) -> BoxFuture<'a, RuntimeHandle> {
        Box::pin(async move {
            if let Some(size) = resources.disk_bytes {
                let key = rootfs.file_name().unwrap().to_string_lossy().into_owned();
                let mut disks = self.disks.lock().unwrap();
                ensure!(
                    disks.get(&key).is_none_or(|existing| size >= *existing),
                    "fake launch cannot shrink a disk"
                );
                disks.insert(key, size);
            }
            let boundary = self.launch_boundary.lock().unwrap().take();
            if let Some(boundary) = boundary {
                boundary.wait().await;
            }
            self.record(format!(
                "launch {incarnation} full={} docker={}",
                network.is_some(),
                docker.is_some()
            ));
            if let Some(network) = network {
                ensure!(network.tap == self.tap, "wrong kind of port");
            }
            ensure!(!self.fail_launch.load(Ordering::SeqCst), "runsc run failed");
            {
                let working_id = rootfs.file_name().unwrap().to_string_lossy().into_owned();
                let mut writers = self.writers.lock().unwrap();
                let concurrent = writers
                    .values()
                    .filter(|working| *working == &working_id)
                    .count()
                    + 1;
                let mut peaks = self.writer_peaks.lock().unwrap();
                let peak = peaks.entry(working_id.clone()).or_default();
                *peak = (*peak).max(concurrent);
                if concurrent > 1 {
                    self.writer_overlaps.fetch_add(1, Ordering::SeqCst);
                }
                ensure!(
                    concurrent == 1,
                    "overlapping runtime writers for working set {working_id}"
                );
                writers.insert(incarnation.into(), working_id);
                self.live.lock().unwrap().insert(incarnation.into());
            }
            ensure!(
                !self.fail_launch_after_spawn.load(Ordering::SeqCst),
                "launch failed after spawning runtime"
            );
            Ok(RuntimeHandle {
                id: incarnation.into(),
                bundle: "/fake/bundle".into(),
                cgroup: "/fake/cgroup".into(),
                asset_id: "0".repeat(64),
                bundle_inode: 1,
                cgroup_inode: 1,
                profile: crate::runtime::SECURITY_PROFILE.into(),
            })
        })
    }
    fn pause<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.record(format!("pause {id}"));
            ensure!(
                self.live.lock().unwrap().contains(id),
                "cannot pause absent runtime"
            );
            self.frozen.lock().unwrap().insert(id.into());
            ensure!(
                !self.fail_pause.load(Ordering::SeqCst),
                "runsc pause timed out"
            );
            Ok(())
        })
    }
    fn resume<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            at_boundary(&self.resume_before).await;
            self.record(format!("resume {id}"));
            ensure!(
                self.live.lock().unwrap().contains(id),
                "cannot resume absent runtime"
            );
            ensure!(
                !self.fail_thaw.load(Ordering::SeqCst),
                "runsc resume timed out"
            );
            self.frozen.lock().unwrap().remove(id);
            let boundary = self.resume_boundary.lock().unwrap().take();
            if let Some(boundary) = boundary {
                boundary.wait().await;
            }
            Ok(())
        })
    }
    fn recover_pause<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.record(format!("recover_pause {id}"));
            ensure!(
                !self.fail_thaw.load(Ordering::SeqCst),
                "runsc resume timed out"
            );
            self.frozen.lock().unwrap().remove(id);
            Ok(())
        })
    }
    fn stop<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.record(format!("stop {id}"));
            self.disappear(id);
            Ok(())
        })
    }
    fn delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.record(format!("delete {id}"));
            ensure!(
                !self.fail_delete.load(Ordering::SeqCst),
                "runtime teardown failed"
            );
            self.disappear(id);
            at_boundary(&self.delete_after).await;
            Ok(())
        })
    }
}

/// One host's parts, kept across reopened hosts (an operator's config change
/// and restart).
pub(crate) struct Harness {
    dir: tempfile::TempDir,
    storage: Arc<FakeStorage>,
    images: Arc<FakeImages>,
    runtime: Arc<FakeRuntime>,
    vm: Arc<FakeRuntime>,
    guest: Arc<Fake>,
    tools: Option<crate::network::fake::Runner>,
    fail_release_network: Arc<StdMutex<BTreeSet<String>>>,
}

impl Harness {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let images = Arc::new(FakeImages::new(dir.path()));
        let storage = Arc::new(FakeStorage::default());
        let vm = Arc::new(FakeRuntime::vm(storage.disks.clone()));
        Self {
            dir,
            storage,
            images,
            runtime: Arc::default(),
            vm,
            guest: Arc::default(),
            tools: None,
            fail_release_network: Arc::default(),
        }
    }

    pub(crate) fn fail_checkpoint_delete(&self, fail: bool) {
        self.storage
            .fail_delete_checkpoint
            .store(fail, Ordering::SeqCst);
    }

    pub(crate) fn has_checkpoint(&self, id: &str) -> bool {
        self.storage.has_checkpoint(id)
    }

    pub(crate) fn storage_calls(&self) -> Vec<String> {
        self.storage.calls()
    }

    pub(crate) fn runtime_calls(&self) -> Vec<String> {
        self.runtime
            .calls()
            .into_iter()
            .chain(self.vm.calls())
            .collect()
    }

    pub(crate) fn pause_checkpoint(&self) -> Arc<FakeBoundary> {
        let boundary = FakeBoundary::new();
        let previous = self
            .storage
            .checkpoint_after
            .lock()
            .unwrap()
            .replace(boundary.clone());
        assert!(previous.is_none(), "checkpoint boundary already pending");
        boundary
    }

    /// A host with `config` (JSON) over the shared parts and catalog.
    pub(crate) fn host(&mut self, config: &str) -> Host {
        let mut value: Value = serde_json::from_str(config).unwrap();
        value["data_dir"] = self.dir.path().to_str().unwrap().into();
        value["minimum_free_bytes"] = 0.into();
        let config: HostConfig = serde_json::from_value(value).unwrap();
        config.validate().unwrap();
        let catalog = Catalog::open(&self.dir.path().join("catalog.sqlite")).unwrap();
        let (guest, gates) = fake_gates();
        self.guest = guest;
        let network = config.network.full.then(|| {
            let (network, tools) = crate::network::fake::network(config.network.clone(), vec![]);
            tools.tools.lock().unwrap().route(RESOLVER, "enp5s0");
            self.tools = Some(tools);
            Arc::new(network)
        });
        let runtimes = crate::backend::Runtimes {
            runsc: config
                .runsc
                .is_some()
                .then(|| self.runtime.clone() as Arc<dyn RuntimeOps>),
            firecracker: config
                .firecracker
                .is_some()
                .then(|| self.vm.clone() as Arc<dyn RuntimeOps>),
        };
        let mut host = Host::with_parts(
            config,
            catalog,
            self.storage.clone(),
            self.images.clone(),
            runtimes,
            gates,
            network,
        );
        let fail_release_network = self.fail_release_network.clone();
        host.network_release_hook = Some(Arc::new(move |incarnation| {
            ensure!(
                !fail_release_network.lock().unwrap().contains(incarnation),
                "network release failed for {incarnation}"
            );
            Ok(())
        }));
        for record in host.catalog.records::<SandboxRecord>("sandboxes").unwrap() {
            host.gates.sync(&record);
        }
        host
    }
}

/// Existing engine tests assert the result of completed work. Production
/// mutation methods now only commit intent; these helpers drive one explicit
/// controller pass without starting a scheduler or relying on wall-clock time.
impl Host {
    async fn create_converged(&mut self, intent: Intent) -> Result<pb::Sandbox> {
        let accepted = self.create(intent).await?;
        self.reconcile(&accepted.id).await?;
        self.get(&accepted.id)
    }

    async fn lifecycle_converged(
        &mut self,
        action: &str,
        value: &str,
        request_id: &str,
        expected_revision: Option<u64>,
    ) -> Result<pb::Sandbox> {
        let accepted = self
            .lifecycle(action, value, request_id, expected_revision)
            .await?;
        self.reconcile(&accepted.id).await?;
        self.get(&accepted.id)
    }

    async fn delete_converged(&mut self, value: &str) -> Result<()> {
        let id = self.find(value)?.id;
        self.delete(value).await?;
        self.reconcile(&id).await
    }
}

fn intent(id: &str, spec: Spec) -> Intent {
    Intent {
        sandbox_id: id.into(),
        name: format!("sandbox-{id}"),
        labels: BTreeMap::new(),
        spec,
    }
}

fn plain() -> Spec {
    Spec {
        image: IMAGE.into(),
        ..Default::default()
    }
}

fn full() -> Spec {
    Spec {
        network: FULL,
        ..plain()
    }
}

fn docker() -> Spec {
    Spec {
        docker: true,
        ..full()
    }
}

const FULL_HOST: &str = r#"{"network":{"full":true,"dns":["192.168.1.1"]}}"#;
const DOCKER_HOST: &str =
    r#"{"network":{"full":true,"dns":["192.168.1.1"]},"docker":{"enabled":true}}"#;

fn state(host: &Host, id: &str) -> String {
    host.find(id).unwrap().state
}

/// The opt-in gate sits in the reserve path itself, before the engine is
/// asked for anything (F43).
#[tokio::test]
async fn reserve_refuses_local_images_unless_the_operator_opted_in() {
    let mut h = Harness::new();
    let local = || Spec {
        image: "docker-daemon:secret:latest".into(),
        ..Default::default()
    };
    let mut host = h.host("{}");
    let error = host.reserve(intent(A, local())).await.unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition, "{error:#}");
    let error = host.create_converged(intent(B, local())).await.unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition, "{error:#}");
    assert!(h.images.resolved().is_empty(), "the engine was asked");
    assert_eq!(code_of(&host.find(A).unwrap_err()), Code::NotFound);
    drop(host);
    let mut host = h.host(r#"{"docker_daemon_images":true}"#);
    host.reserve(intent(A, local())).await.unwrap();
    assert_eq!(h.images.resolved(), ["docker-daemon:secret:latest"]);
    assert_eq!(state(&host, A), "reserved");
}

/// Turning Docker off keeps every Docker sandbox from launching again: a
/// reservation's create, a suspended one's cold start, a re-reserve (F46).
#[tokio::test]
async fn launches_need_the_docker_engine_to_still_be_offered() {
    let mut h = Harness::new();
    let mut host = h.host(DOCKER_HOST);
    host.reserve(intent(A, docker())).await.unwrap();
    host.create_converged(intent(B, docker())).await.unwrap();
    assert_eq!(state(&host, B), "running");
    host.lifecycle_converged("suspend", B, "", None)
        .await
        .unwrap();
    assert_eq!(state(&host, B), "suspended");
    drop(host);
    let launches = h.runtime.launches();
    assert_eq!(launches, 1);
    let mut host = h.host(FULL_HOST);
    let refused = |error: anyhow::Error| {
        assert_eq!(code_of(&error), Code::FailedPrecondition, "{error:#}");
        assert!(format!("{error:#}").contains("docker.enabled"), "{error:#}");
    };
    refused(
        host.create_converged(intent(A, docker()))
            .await
            .unwrap_err(),
    );
    assert_eq!(state(&host, A), "reserved");
    refused(
        host.lifecycle_converged("start", B, "", None)
            .await
            .unwrap_err(),
    );
    assert_eq!(state(&host, B), "suspended");
    refused(host.reserve(intent(A, docker())).await.unwrap_err());
    assert_eq!(h.runtime.launches(), launches, "a Docker profile launched");
    // A FULL sandbox without Docker still starts there.
    host.create_converged(intent(new_uuid().as_str(), full()))
        .await
        .unwrap();
}

/// A pause can freeze before failing. A later Suspend observes that live
/// paused incarnation, thaws it and obtains a Hold before sealing its files.
#[tokio::test]
async fn suspending_after_a_partial_pause_observes_and_holds_the_live_guest() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.create_converged(intent(A, plain())).await.unwrap();
    let incarnation = host.find(A).unwrap().runtime.unwrap().id;
    h.runtime.fail_pause.store(true, Ordering::SeqCst);
    host.lifecycle_converged("pause", A, "", None)
        .await
        .unwrap_err();
    h.runtime.fail_pause.store(false, Ordering::SeqCst);
    let failed = host.find(A).unwrap();
    assert_eq!(failed.desired_execution, DesiredExecution::Paused);
    assert!(!failed.admits());
    assert!(failed.runtime.is_some());
    let holds = h.guest.holds.load(Ordering::SeqCst);
    let suspended = host
        .lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    assert_eq!(
        suspended.state.as_known(),
        Some(pb::SandboxState::SANDBOX_STATE_SUSPENDED)
    );
    assert!(
        h.guest.holds.load(Ordering::SeqCst) > holds,
        "a live guest was torn down without a Hold"
    );
    assert!(h.runtime.calls().contains(&format!("delete {incarnation}")));
    let record = host.find(A).unwrap();
    assert!(record.runtime.is_none() && record.checkpoint.is_some());
}

/// Snapshot names are metadata: dotted names work throughout snapshot operations
/// without becoming sandbox names, runtime hostnames or storage identities.
#[tokio::test]
async fn dotted_snapshot_names_resolve_without_relaxing_sandbox_names() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    let name = "base.1";
    let dotted_sandbox = || {
        let mut value = intent(B, plain());
        value.name = name.into();
        value
    };
    assert_eq!(
        code_of(&host.reserve(dotted_sandbox()).await.unwrap_err()),
        Code::InvalidArgument
    );
    assert_eq!(
        code_of(&host.create_converged(dotted_sandbox()).await.unwrap_err()),
        Code::InvalidArgument
    );
    assert!(h.images.resolved().is_empty());
    host.create_converged(intent(A, plain())).await.unwrap();
    for bad in ["", ".", "..", "../base", "base/1"] {
        assert_eq!(
            code_of(&host.create_snapshot(A, bad).await.unwrap_err()),
            Code::InvalidArgument,
            "{bad:?}"
        );
    }
    assert!(host.list_snapshots().unwrap().is_empty());
    let snapshot = host.create_snapshot(A, name).await.unwrap();
    validate_id(&snapshot.id).unwrap();
    assert_eq!(host.get_snapshot(name).unwrap(), snapshot);
    assert_eq!(host.get_snapshot(&snapshot.id).unwrap(), snapshot);
    assert_eq!(host.create_snapshot(A, name).await.unwrap(), snapshot);
    assert_eq!(code_of(&host.get(name).unwrap_err()), Code::InvalidArgument);
    let generation = host.snapshot_by_id(&snapshot.id).unwrap().generation;
    validate_id(&generation).unwrap();
    assert!(h.storage.has_checkpoint(&generation));
    assert!(!h.storage.has_checkpoint(name));
    host.create_converged(intent(
        B,
        Spec {
            snapshot: name.into(),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    assert_eq!(
        host.find(B).unwrap().origin.as_deref(),
        Some(snapshot.id.as_str())
    );
    assert_eq!(
        host.get_snapshot(name).unwrap().referenced_by,
        vec![B.to_owned()]
    );
    assert_eq!(
        code_of(&host.create_snapshot(B, name).await.unwrap_err()),
        Code::AlreadyExists
    );
    assert_eq!(
        code_of(&host.delete_snapshot(name).await.unwrap_err()),
        Code::FailedPrecondition
    );
    host.delete_converged(B).await.unwrap();
    host.delete_snapshot(name).await.unwrap();
    host.delete_snapshot(&snapshot.id).await.unwrap();
    assert_eq!(
        code_of(&host.get_snapshot(name).unwrap_err()),
        Code::NotFound
    );
    assert_eq!(
        code_of(&host.get_snapshot(&snapshot.id).unwrap_err()),
        Code::NotFound
    );
    assert!(!h.storage.has_checkpoint(&generation));
}

/// A live capture that no snapshot record pinned (a crash in between) is
/// collected by the startup sweep, and so is a checkpoint whose generation
/// was never recorded; a pinned snapshot is kept (F47).
#[tokio::test]
async fn interrupted_live_snapshots_are_collected_and_pinned_ones_kept() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.create_converged(intent(A, plain())).await.unwrap();
    let record = host.find(A).unwrap();
    let orphan = host.capture_live(&record).await.unwrap();
    let kept = host.create_snapshot(A, "kept").await.unwrap();
    let kept = host.snapshot_by_id(&kept.id).unwrap().generation;
    let bare = new_uuid();
    host.catalog
        .put_record("pending_generations", &bare, &json!({"source": A}))
        .unwrap();
    h.storage
        .checkpoint(record.working.as_ref().unwrap(), &bare)
        .await
        .unwrap();
    assert!(h.storage.has_checkpoint(&orphan.id));
    host.sweep_orphans().await.unwrap();
    assert!(
        host.catalog
            .record::<Generation>("generations", &orphan.id)
            .unwrap()
            .is_none()
    );
    assert!(
        !h.storage.has_checkpoint(&orphan.id),
        "an unpinned capture survived"
    );
    assert!(
        !h.storage.has_checkpoint(&bare),
        "an unrecorded capture survived"
    );
    assert!(
        host.catalog
            .record::<Generation>("generations", &kept)
            .unwrap()
            .is_some()
    );
    assert!(h.storage.has_checkpoint(&kept));
    assert!(
        host.catalog
            .record_ids("pending_generations")
            .unwrap()
            .is_empty()
    );
    assert_eq!(host.get_snapshot("kept").unwrap().name, "kept");
}

/// Releasing a FULL incarnation removes its MAC/IP pinning and its lease
/// (F47).
#[tokio::test]
async fn released_full_incarnations_lose_their_port_pinning() {
    let mut h = Harness::new();
    let mut host = h.host(FULL_HOST);
    host.create_converged(intent(A, full())).await.unwrap();
    let incarnation = host.find(A).unwrap().runtime.unwrap().id;
    let lease: Lease = host
        .catalog
        .record("leases", &incarnation)
        .unwrap()
        .unwrap();
    let tools = h.tools.clone().unwrap().tools;
    assert_eq!(tools.lock().unwrap().ports.len(), 1);
    assert!(
        h.runtime
            .calls()
            .contains(&format!("launch {incarnation} full=true docker=false"))
    );
    host.lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    let tools = tools.lock().unwrap();
    assert!(tools.ports.is_empty(), "{:?}", tools.ports);
    assert!(tools.called(&format!(
        "/usr/bin/ip neigh del {} dev bruh-sb0",
        lease.address
    )));
    assert!(
        host.catalog
            .record::<Lease>("leases", &incarnation)
            .unwrap()
            .is_none()
    );
}

/// Once shutdown begins every mutation is refused with `unavailable`, before
/// any work (F47).
#[tokio::test]
async fn mutations_are_refused_once_the_host_is_closing() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.create_converged(intent(A, plain())).await.unwrap();
    host.closing().store(true, Ordering::SeqCst);
    let unavailable = |result: Result<()>| {
        let error = result.unwrap_err();
        assert_eq!(code_of(&error), Code::Unavailable, "{error:#}");
    };
    unavailable(host.reserve(intent(B, plain())).await.map(drop));
    unavailable(host.create_converged(intent(B, plain())).await.map(drop));
    unavailable(
        host.lifecycle_converged("suspend", A, "", None)
            .await
            .map(drop),
    );
    unavailable(host.create_snapshot(A, "snap").await.map(drop));
    unavailable(host.delete_converged(A).await);
    assert_eq!(state(&host, A), "running");
    assert_eq!(h.runtime.launches(), 1);
}

/// A freeze whose `runsc pause` fails after freezing the runtime still
/// thaws it: the sandbox stays running and is not left frozen behind open
/// admission (F48).
#[tokio::test]
async fn a_failed_freeze_still_thaws_the_sandbox() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.create_converged(intent(A, plain())).await.unwrap();
    let incarnation = host.find(A).unwrap().runtime.unwrap().id;
    h.runtime.fail_pause.store(true, Ordering::SeqCst);
    let error = host.create_snapshot(A, "snap").await.unwrap_err();
    assert!(
        format!("{error:#}").contains("runsc pause timed out"),
        "{error:#}"
    );
    assert!(h.runtime.frozen().is_empty(), "left frozen");
    assert!(
        h.runtime
            .calls()
            .contains(&format!("recover_pause {incarnation}"))
    );
    let record = host.find(A).unwrap();
    assert_eq!(record.state, "running");
    assert!(record.admits());
    assert_eq!(
        code_of(&host.get_snapshot("snap").unwrap_err()),
        Code::NotFound
    );

    // If thawing itself fails, the sandbox is fenced in recovery_required.
    h.runtime.fail_thaw.store(true, Ordering::SeqCst);
    let error = host.create_snapshot(A, "snap").await.unwrap_err();
    assert!(
        format!("{error:#}").contains("could not be thawed"),
        "{error:#}"
    );
    let record = host.find(A).unwrap();
    assert_eq!(record.state, "recovery_required");
    assert!(!record.ready && !record.admits());
    assert_eq!(record.ready_reason, "SnapshotThawUnknown");
    let public = host.get(A).unwrap();
    assert_eq!(
        public.state.as_known(),
        Some(pb::SandboxState::SANDBOX_STATE_RECOVERY_REQUIRED)
    );
    let status = public.status.as_option().unwrap();
    let ready = status
        .conditions
        .iter()
        .find(|condition| condition.r#type == "Ready")
        .unwrap();
    assert_eq!(
        ready.status.as_known(),
        Some(pb::ConditionStatus::CONDITION_STATUS_UNKNOWN)
    );
    assert_eq!(ready.reason, "SnapshotThawUnknown");
    assert_eq!(ready.observed_generation, record.generation);
}

/// Create retries reuse their durable operation. A temporary launch fault
/// leaves accepted Running intent pending instead of requiring deletion.
#[tokio::test]
async fn create_retry_returns_completed_sandbox_and_retries_pending_creation() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    let first = host.create_converged(intent(A, plain())).await.unwrap();
    let second = host.create_converged(intent(A, plain())).await.unwrap();
    assert_eq!(second.id, first.id);
    assert_eq!(second.state, pb::SandboxState::SANDBOX_STATE_RUNNING);
    assert_eq!(h.runtime.launches(), 1);

    h.runtime.fail_launch.store(true, Ordering::SeqCst);
    host.create_converged(intent(B, plain())).await.unwrap_err();
    let pending = host.find(B).unwrap();
    assert_eq!(pending.desired_execution, DesiredExecution::Running);
    assert!(!pending.admits());
    let op = super::operation_id("create", B);
    assert_eq!(
        host.catalog.operation(&op).unwrap().unwrap().state,
        "pending"
    );
    h.runtime.fail_launch.store(false, Ordering::SeqCst);
    host.create_converged(intent(B, plain())).await.unwrap();
    assert_eq!(host.find(B).unwrap().generation, pending.generation);
    assert_eq!(state(&host, B), "running");
    assert_eq!(
        host.catalog.operation(&op).unwrap().unwrap().state,
        "completed"
    );
}

const GVISOR: i32 = pb::Runtime::RUNTIME_GVISOR as i32;
const FIRECRACKER: i32 = pb::Runtime::RUNTIME_FIRECRACKER as i32;

fn on(runtime: i32, spec: Spec) -> Spec {
    Spec { runtime, ..spec }
}

fn runtimes(info: &pb::Host) -> Vec<i32> {
    info.capabilities
        .runtimes
        .iter()
        .map(|runtime| runtime.to_i32())
        .collect()
}

/// The host's default runs a spec without a runtime; a spec may name any
/// offered one, and every later lifecycle call goes to the runtime that
/// launched it.
#[tokio::test]
async fn runtimes_are_chosen_per_host_and_per_sandbox() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"firecracker":{}}"#);
    let info = host.get_host(false).await.unwrap();
    assert_eq!(info.runtime, "runsc fake");
    assert_eq!(runtimes(&info), [GVISOR, FIRECRACKER]);
    host.create_converged(intent(A, plain())).await.unwrap();
    host.create_converged(intent(B, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    assert_eq!(host.find(A).unwrap().runtime_kind, RuntimeKind::Gvisor);
    assert_eq!(host.find(B).unwrap().runtime_kind, RuntimeKind::Firecracker);
    assert_eq!((h.runtime.launches(), h.vm.launches()), (1, 1));
    let runsc_calls = h.runtime.calls();
    let incarnation = host.find(B).unwrap().runtime.unwrap().id;
    host.lifecycle_converged("pause", B, "", None)
        .await
        .unwrap();
    host.lifecycle_converged("start", B, "", None)
        .await
        .unwrap();
    host.lifecycle_converged("suspend", B, "", None)
        .await
        .unwrap();
    host.lifecycle_converged("start", B, "", None)
        .await
        .unwrap();
    assert_eq!(h.vm.launches(), 2);
    for call in ["pause", "resume", "stop", "delete"] {
        assert!(
            h.vm.calls().contains(&format!("{call} {incarnation}")),
            "{call}: {:?}",
            h.vm.calls()
        );
    }
    assert_eq!(
        h.runtime.calls(),
        runsc_calls,
        "Firecracker lifecycle touched runsc"
    );
    // The spec keeps what was asked for; the record what runs.
    assert_eq!(host.get(B).unwrap().spec.runtime.to_i32(), FIRECRACKER);
    assert_eq!(host.get(A).unwrap().spec.runtime.to_i32(), 0);
    assert_eq!(host.get(A).unwrap().runtime.to_i32(), GVISOR);
    assert_eq!(host.get(B).unwrap().runtime.to_i32(), FIRECRACKER);

    const C: &str = "00000000-0000-4000-8000-000000000003";
    let error = host.reserve(intent(C, on(7, plain()))).await.unwrap_err();
    assert_eq!(code_of(&error), Code::InvalidArgument, "{error:#}");
    drop(host);
    // Turning the runtime off keeps its sandboxes from launching again.
    let mut host = h.host("{}");
    let error = host.lifecycle_converged("suspend", B, "", None).await;
    assert!(error.is_err(), "suspended without its runtime");
    let error = host
        .reserve(intent(C, on(FIRECRACKER, plain())))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition, "{error:#}");
    let info = host.get_host(false).await.unwrap();
    assert_eq!(runtimes(&info), [GVISOR]);
}

#[tokio::test]
async fn a_firecracker_only_host_defaults_to_it() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"runsc":null,"firecracker":{},"runtime":"firecracker"}"#);
    let info = host.get_host(false).await.unwrap();
    assert_eq!(info.runtime, "firecracker v1.0.0-fake");
    assert_eq!(runtimes(&info), [FIRECRACKER]);
    host.create_converged(intent(A, plain())).await.unwrap();
    assert_eq!(h.vm.launches(), 1);
    let error = host
        .create_converged(intent(B, on(GVISOR, plain())))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition, "{error:#}");
    assert_eq!(h.runtime.launches(), 0);
    // A default first, whichever it is.
    drop(host);
    let host = h.host(r#"{"firecracker":{},"runtime":"firecracker"}"#);
    let info = {
        let mut host = host;
        host.get_host(false).await.unwrap()
    };
    assert_eq!(runtimes(&info), [FIRECRACKER, GVISOR]);
}

#[test]
fn the_default_runtime_must_be_configured() {
    let config = |json: &str| serde_json::from_str::<HostConfig>(json).unwrap().validate();
    config("{}").unwrap();
    config(r#"{"firecracker":{},"runtime":"firecracker"}"#).unwrap();
    config(r#"{"runtime":"firecracker"}"#).unwrap_err();
    config(r#"{"runtime":"gvisor"}"#).unwrap();
    config(r#"{"runtime":"runsc","firecracker":{}}"#).unwrap();
    config(r#"{"runsc":null}"#).unwrap_err();
    config(r#"{"firecracker":{"uid":0}}"#).unwrap_err();
    config(r#"{"firecracker":{"disk_bytes":1024}}"#).unwrap_err();
    assert!(serde_json::from_str::<HostConfig>(r#"{"runtime":"kata"}"#).is_err());
}

/// A microVM's FULL port is a tap the VMM's user owns on the same bridge,
/// pinned like a veth; no namespace is made for it.
#[tokio::test]
async fn full_microvms_get_a_tap_on_the_bridge() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"network":{"full":true,"dns":["192.168.1.1"]},"firecracker":{}}"#);
    host.create_converged(intent(A, on(FIRECRACKER, full())))
        .await
        .unwrap();
    let incarnation = host.find(A).unwrap().runtime.unwrap().id;
    let tap = crate::network::veth_name(&incarnation);
    let tools = h.tools.clone().unwrap().tools;
    {
        let tools = tools.lock().unwrap();
        assert_eq!(tools.ports.len(), 1);
        assert!(
            tools.called(&format!(
                "/usr/bin/ip -batch -\ntuntap add dev {tap} mode tap user 61000 group 61000\n\
                 link set {tap} master bruh-sb0\n"
            )),
            "{:#?}",
            tools.calls
        );
        assert!(!tools.called("/usr/bin/ip netns add"), "{:#?}", tools.calls);
        assert!(!tools.called(&format!("/usr/bin/ip -n bruh-sb-{incarnation}")));
    }
    // runsc keeps its veth pair on the same host.
    host.create_converged(intent(B, full())).await.unwrap();
    assert!(tools.lock().unwrap().called("/usr/bin/ip netns add"));
    host.lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    assert_eq!(tools.lock().unwrap().ports.len(), 1);
}

/// A firecracker generation holds a disk image: it can start a firecracker
/// sandbox, never a runsc one.
#[tokio::test]
async fn firecracker_snapshots_only_start_under_firecracker() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"firecracker":{}}"#);
    host.create_converged(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    let snapshot = host.create_snapshot(A, "vm-snap").await.unwrap();
    assert_eq!(snapshot.runtime.to_i32(), FIRECRACKER);
    let from = |runtime: i32| Spec {
        snapshot: "vm-snap".into(),
        runtime,
        ..Default::default()
    };
    let error = host.reserve(intent(B, from(0))).await.unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition, "{error:#}");
    assert!(
        format!("{error:#}").contains("runtime firecracker"),
        "{error:#}"
    );
    host.create_converged(intent(B, from(FIRECRACKER)))
        .await
        .unwrap();
    assert_eq!(state(&host, B), "running");
    // The other way round works: a runsc tree becomes a disk image.
    const C: &str = "00000000-0000-4000-8000-000000000003";
    const D: &str = "00000000-0000-4000-8000-000000000004";
    host.create_converged(intent(C, plain())).await.unwrap();
    host.create_snapshot(C, "gvisor-snap").await.unwrap();
    let spec = Spec {
        snapshot: "gvisor-snap".into(),
        runtime: FIRECRACKER,
        ..Default::default()
    };
    host.create_converged(intent(D, spec)).await.unwrap();
    assert_eq!((h.vm.launches(), h.runtime.launches()), (3, 1));
}

/// A microVM runtime's base is built once per image base, at reservation,
/// and every create is a snapshot of it: no per-sandbox preparation.
#[tokio::test]
async fn microvm_bases_are_built_once_ahead_of_create() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"firecracker":{}}"#);
    host.reserve(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    let prepared = || {
        h.vm.calls()
            .iter()
            .filter(|c| c.starts_with("prepare_base"))
            .count()
    };
    assert_eq!(prepared(), 1, "built at reservation");
    let bases = host
        .catalog
        .records::<DerivedBase>("derived_bases")
        .unwrap();
    assert_eq!(bases.len(), 1);
    let base = bases[0].checkpoint.clone();
    assert!(h.storage.has_checkpoint(&base.id));
    // The staging working set it was prepared in is gone.
    assert!(h.storage.working.lock().unwrap().is_empty());
    host.create_converged(intent(A, Spec::default()))
        .await
        .unwrap();
    host.create_converged(intent(B, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    assert_eq!(prepared(), 1, "creates snapshot the base");
    assert_eq!(h.storage.working.lock().unwrap().len(), 2);
    // gVisor sandboxes never need one.
    const C: &str = "00000000-0000-4000-8000-000000000003";
    host.create_converged(intent(C, plain())).await.unwrap();
    assert_eq!(
        host.catalog
            .records::<DerivedBase>("derived_bases")
            .unwrap()
            .len(),
        1
    );
    // A base whose subvolume vanished is rebuilt.
    h.storage.checkpoints.lock().unwrap().remove(&base.id);
    const D: &str = "00000000-0000-4000-8000-000000000004";
    host.create_converged(intent(D, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    assert_eq!(prepared(), 2);
}

/// A base build interrupted after its checkpoint but before its record is
/// collected at startup; recorded bases are kept.
#[tokio::test]
async fn interrupted_base_builds_are_swept() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"firecracker":{}}"#);
    host.reserve(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    let kept = host
        .catalog
        .records::<DerivedBase>("derived_bases")
        .unwrap()[0]
        .checkpoint
        .id
        .clone();
    let orphan = "11111111-1111-4111-8111-111111111111";
    h.storage.checkpoints.lock().unwrap().insert(
        orphan.into(),
        Checkpoint {
            id: orphan.into(),
            uuid: new_uuid(),
            filesystem_profile: crate::storage::FILESYSTEM_PROFILE.into(),
        },
    );
    host.catalog
        .put_record("pending_derived_bases", orphan, &json!({"key": "x"}))
        .unwrap();
    host.sweep_orphans().await.unwrap();
    assert!(!h.storage.has_checkpoint(orphan));
    assert!(h.storage.has_checkpoint(&kept));
    assert!(
        host.catalog
            .record_ids("pending_derived_bases")
            .unwrap()
            .is_empty()
    );
}

/// A live snapshot of a microVM freezes its filesystem instead of a guest
/// `sync`, and thaws after resuming.
#[tokio::test]
async fn live_microvm_snapshots_freeze_the_guest_filesystem() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"firecracker":{}}"#);
    host.create_converged(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    let incarnation = host.find(A).unwrap().runtime.unwrap().id;
    host.create_snapshot(A, "frozen").await.unwrap();
    let calls: Vec<String> =
        h.vm.calls()
            .into_iter()
            .filter(|c| c.ends_with(&incarnation) && !c.starts_with("launch"))
            .collect();
    assert_eq!(
        calls,
        [
            format!("quiesce {incarnation}"),
            format!("pause {incarnation}"),
            format!("resume {incarnation}"),
            format!("unquiesce {incarnation}"),
        ]
    );
    assert!(
        h.guest.runs().iter().all(|run| !run.contains("sync")),
        "{:?}",
        h.guest.runs()
    );
}

/// Memory suspension saves the guest instead of stopping it; the start
/// restores it and releases the hold the suspension took. gVisor refuses it.
#[tokio::test]
async fn memory_suspension_resumes_warm() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"firecracker":{}}"#);
    assert!(
        host.get_host(false)
            .await
            .unwrap()
            .capabilities
            .suspend_memory
    );
    host.create_converged(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    let first = host.find(A).unwrap().runtime.unwrap().id;
    host.lifecycle_converged("suspend-memory", A, "", None)
        .await
        .unwrap();
    let record = host.find(A).unwrap();
    assert_eq!(record.state, "suspended");
    assert_eq!(
        host.get(A).unwrap().suspend_mode.to_i32(),
        pb::SuspendMode::SUSPEND_MODE_MEMORY as i32
    );
    let generation = host
        .generation(record.checkpoint.as_ref().unwrap())
        .unwrap();
    let saved = generation.memory.clone().expect("memory saved");
    assert_eq!(generation.consistency, "memory");
    assert_eq!(saved.resources, record.resources);
    let calls = h.vm.calls();
    assert!(calls.contains(&format!("save_memory {first}")), "{calls:?}");
    assert!(calls.contains(&format!("delete {first}")));
    assert!(
        !calls.contains(&format!("stop {first}")),
        "stopped, not saved"
    );
    host.lifecycle_converged("start", A, "", None)
        .await
        .unwrap();
    let second = host.find(A).unwrap().runtime.unwrap().id;
    assert!(h.vm.calls().contains(&format!("restore {second}")));
    assert_eq!(h.guest.releases(), std::slice::from_ref(&saved.hold_token));
    assert_eq!(state(&host, A), "running");
    assert_eq!(host.get(A).unwrap().suspend_mode.to_i32(), 0);
    host.lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    assert_eq!(
        host.get(A).unwrap().suspend_mode.to_i32(),
        pb::SuspendMode::SUSPEND_MODE_FILESYSTEM as i32
    );

    // gVisor cannot.
    host.create_converged(intent(B, plain())).await.unwrap();
    let error = host
        .lifecycle_converged("suspend-memory", B, "", None)
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::Unimplemented, "{error:#}");
    assert_eq!(state(&host, B), "running");
}

/// A snapshot of a memory-suspended sandbox clones warm, as its source ran:
/// other resources or network modes are refused, unspecified ones adopted.
#[tokio::test]
async fn memory_snapshots_clone_warm_with_their_sources_shape() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"firecracker":{}}"#);
    let source = Spec {
        cpu_millis: 2000,
        ..on(FIRECRACKER, plain())
    };
    host.create_converged(intent(A, source)).await.unwrap();
    host.lifecycle_converged("suspend-memory", A, "", None)
        .await
        .unwrap();
    let snapshot = host.create_snapshot(A, "warm").await.unwrap();
    assert_eq!(
        snapshot.mode.to_i32(),
        pb::SuspendMode::SUSPEND_MODE_MEMORY as i32
    );
    let clone = |cpu_millis: u32, network: i32| Spec {
        snapshot: "warm".into(),
        runtime: FIRECRACKER,
        cpu_millis,
        network,
        ..Default::default()
    };
    let error = host.reserve(intent(B, clone(1000, 0))).await.unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition, "{error:#}");
    assert!(format!("{error:#}").contains("resources"), "{error:#}");
    let error = host.reserve(intent(B, clone(0, FULL))).await.unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition, "{error:#}");
    host.create_converged(intent(B, clone(0, 0))).await.unwrap();
    let record = host.find(B).unwrap();
    assert_eq!(record.resources.cpu_millis, 2000);
    assert!(
        h.vm.calls()
            .contains(&format!("restore {}", record.runtime.unwrap().id))
    );
    assert_eq!(h.guest.releases().len(), 1);
}
