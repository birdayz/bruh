//! Registry images are data, never host programs. Skopeo selects/fetches digest-
//! pinned content; umoci is the OCI-aware whiteout/hardlink-safe unpacker. The OCI
//! runtime bundle produced by umoci is *not* a host runtime specification: its
//! config, hooks, entrypoint, healthchecks and mounts are never executed/imported.
//!
//! Each cache entry is a read-only Btrfs subvolume containing verified OCI blobs,
//! a sanitized rootfs, and service-owned metadata. Staging is root-only, and a
//! failed pull/unpack is retained unpublished for explicit recovery. The host
//! must provide disk/quota admission; compressed image size does not bound unpack
//! size. Registry credentials use the host's normal root-owned skopeo config.

use crate::runtime::OperationLocks;
use crate::storage::{
    SubvolStamp, acquire_lock, btrfs_create, btrfs_set_readonly, btrfs_sync, btrfs_uuid,
    ensure_absent, ensure_btrfs, ensure_no_nested_subvolumes, ensure_private_dir, ensure_root,
    immutable_subvolume, open_directory, publish_directory, read_json_nofollow, require_root,
    run_command, stamp_path, validate_absolute, validate_owned_directory, validate_uuid,
    write_json_new,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{CString, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Includes removal of set-ID bits, security/trusted xattrs and special files.
/// Changing unpack/sanitization semantics requires a new profile/cache identity.
pub const MATERIALIZATION_PROFILE: &str = "oci-umoci-btrfs-v1";
const IMAGE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_JSON_BYTES: u64 = 16 * 1024 * 1024;
const MAX_COMPRESSED_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_LAYERS: usize = 2048;
const MAX_TREE_ENTRIES: usize = 2_000_000;
const MAX_TREE_DEPTH: usize = 128;
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const DOCKER_INDEX: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

impl FromStr for Platform {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let fields = value.split('/').collect::<Vec<_>>();
        ensure!(
            matches!(fields.len(), 2 | 3),
            "platform must be linux/architecture[/variant]"
        );
        ensure!(fields[0] == "linux", "only Linux OCI images are supported");
        ensure!(
            matches!(
                fields[1],
                "amd64" | "arm64" | "arm" | "386" | "ppc64le" | "s390x" | "riscv64"
            ),
            "unsupported OCI architecture"
        );
        let variant = fields.get(2).map(|value| (*value).to_owned());
        if let Some(variant) = &variant {
            ensure!(
                !variant.is_empty()
                    && variant.len() <= 32
                    && variant.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b == b'_'
                        || b == b'-'),
                "invalid platform variant"
            );
        }
        Ok(Self {
            os: fields[0].into(),
            architecture: fields[1].into(),
            variant,
        })
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.os, self.architecture)?;
        if let Some(variant) = &self.variant {
            write!(formatter, "/{variant}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageBlob {
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub digest: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub urls: Vec<String>,
}

/// Configuration for an optional *guest* application. In particular, `user` is
/// not a host account and never overrides the host's unprivileged workload policy.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImageConfig {
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub working_dir: String,
    pub user: String,
    pub stop_signal: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResolvedImage {
    pub source_reference: String,
    /// A registry repository plus the selected single-platform manifest digest.
    /// It contains no mutable tag and is the only reference used by copy/unpack.
    pub pinned_reference: String,
    pub digest: String,
    pub platform: Platform,
    pub config_digest: String,
    pub layers: Vec<ImageBlob>,
    pub diff_ids: Vec<String>,
    pub config: ImageConfig,
    /// Exact authenticated bytes allow saved resolution metadata to be checked
    /// against its digests, including when Docker media types become OCI types.
    pub manifest_json: String,
    pub config_json: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BaseImage {
    pub id: String,
    pub rootfs: PathBuf,
    pub uuid: String,
    pub materialization_profile: String,
    pub oci_manifest_digest: String,
    pub unpacker_version: String,
    pub resolved: ResolvedImage,
}

#[cfg(test)]
type InspectHook =
    Arc<dyn Fn(&str, &Platform, bool) -> crate::backend::BoxFuture<'static, Vec<u8>> + Send + Sync>;
#[cfg(test)]
type DaemonIdHook = Arc<dyn Fn(&str) -> crate::backend::BoxFuture<'static, String> + Send + Sync>;
#[cfg(test)]
type ConvertDaemonHook = Arc<
    dyn Fn(&str, &Platform) -> crate::backend::BoxFuture<'static, (Vec<u8>, Vec<u8>)> + Send + Sync,
>;
#[cfg(test)]
type ToolVersionHook =
    Arc<dyn Fn(&str) -> crate::backend::BoxFuture<'static, String> + Send + Sync>;
#[cfg(test)]
type LoadBaseHook = Arc<dyn Fn(&str, Option<&ResolvedImage>) -> Result<BaseImage> + Send + Sync>;
#[cfg(test)]
type BuildBaseHook = Arc<
    dyn Fn(&str, &ResolvedImage) -> crate::backend::BoxFuture<'static, BaseImage> + Send + Sync,
>;

#[cfg(test)]
#[derive(Default)]
struct ImageHooks {
    inspect: Option<InspectHook>,
    daemon_id: Option<DaemonIdHook>,
    convert_daemon: Option<ConvertDaemonHook>,
    tool_version: Option<ToolVersionHook>,
    load_base: Option<LoadBaseHook>,
    build_base: Option<BuildBaseHook>,
}

struct Inner {
    root: PathBuf,
    _lock: File,
    operations: OperationLocks,
    /// Bases that passed full load_base validation, with the subvolume stamp
    /// seen then. A sealed base is never modified, and editing one would have to
    /// unseal it and move its generation, so an unchanged read-only stamp with
    /// the same UUID stands for the full check.
    verified: std::sync::Mutex<HashMap<String, (BaseImage, SubvolStamp)>>,
    /// Successful resolutions of digest-pinned references by (normalized
    /// reference, requested platform). Pinned content is immutable.
    pinned: std::sync::Mutex<HashMap<(String, String), ResolvedImage>>,
    #[cfg(test)]
    hooks: Option<ImageHooks>,
}

#[derive(Clone)]
pub struct Images {
    inner: Arc<Inner>,
}

impl Images {
    /// Normally `Storage::root()/images`. No registry access or image code runs
    /// in this constructor; the path is created/validated as root-owned 0700.
    pub fn new(root: PathBuf) -> Result<Self> {
        ensure_root(&root)?;
        ensure_private_dir(&root.join("bases"))?;
        ensure_private_dir(&root.join("staging"))?;
        let lock = acquire_lock(&root.join(".images.lock"))?;
        sweep_daemon_scratch(&root.join("staging"));
        Ok(Self {
            inner: Arc::new(Inner {
                root,
                _lock: lock,
                operations: OperationLocks::default(),
                verified: std::sync::Mutex::new(HashMap::new()),
                pinned: std::sync::Mutex::new(HashMap::new()),
                #[cfg(test)]
                hooks: None,
            }),
        })
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    fn require_root(&self) -> Result<()> {
        #[cfg(test)]
        if self.inner.hooks.is_some() {
            return Ok(());
        }
        require_root()
    }

    fn ensure_btrfs(&self) -> Result<()> {
        #[cfg(test)]
        if self.inner.hooks.is_some() {
            return Ok(());
        }
        ensure_btrfs(self.root())
    }

    pub async fn check(&self) -> Result<()> {
        self.require_root()?;
        self.ensure_btrfs()?;
        self.tool_version("/usr/bin/skopeo").await?;
        self.tool_version("/usr/bin/umoci").await?;
        Ok(())
    }

    /// Resolve a tag/index to an exact platform manifest, config and layer set.
    /// Every request after the first raw manifest lookup is digest-pinned.
    ///
    /// A reference pinned with `@sha256:` names immutable content, so it is
    /// answered without the registry when this service has resolved it before,
    /// or when a verified base exists for that manifest digest, platform and
    /// repository. Mutable tags always ask the registry.
    pub async fn resolve(&self, reference: &str, platform: &str) -> Result<ResolvedImage> {
        self.require_root()?;
        if reference.starts_with(DAEMON) {
            return self.resolve_daemon(reference, platform).await;
        }
        let source = RegistryReference::parse(reference)?;
        let requested = Platform::from_str(platform)?;
        if let Some(resolved) = self.pinned_resolution(&source, &requested) {
            return Ok(resolved);
        }
        let _guard = self
            .inner
            .operations
            .lock(&format!("resolve:{}:{requested}", source.normalized))
            .await;
        if source.digest.is_some()
            && let Some(resolved) = self.pinned_resolution(&source, &requested)
        {
            return Ok(resolved);
        }
        let resolved = self.resolve_remote(&source, &requested).await?;
        if source.digest.is_some() {
            lock(&self.inner.pinned).insert(
                (source.normalized.clone(), requested.to_string()),
                resolved.clone(),
            );
        }
        Ok(resolved)
    }

    fn pinned_resolution(
        &self,
        source: &RegistryReference,
        requested: &Platform,
    ) -> Option<ResolvedImage> {
        let digest = source.digest.as_ref()?;
        let key = (source.normalized.clone(), requested.to_string());
        if let Some(resolved) = lock(&self.inner.pinned).get(&key) {
            return Some(resolved.clone());
        }
        // A manifest (not index) digest maps straight to its cache entry. Any
        // failure here only means "ask the registry"; materialize re-verifies.
        let id = cache_id_for(digest, requested);
        let base = self.load_base(&id, None).ok()?;
        let pinned = RegistryReference::parse(&base.resolved.pinned_reference).ok()?;
        if base.resolved.digest != *digest
            || base.resolved.platform != *requested
            || pinned.repository != source.repository
        {
            return None;
        }
        let resolved = ResolvedImage {
            source_reference: source.normalized.clone(),
            ..base.resolved
        };
        validate_resolved(&resolved).ok()?;
        lock(&self.inner.pinned).insert(key, resolved.clone());
        Some(resolved)
    }

    /// A local image, pinned by the engine's image ID. Resolution through
    /// skopeo exports the image (`docker save`), so it is remembered per ID in
    /// `daemon/`, and a tag that still names the same ID costs one API call.
    async fn resolve_daemon(&self, reference: &str, platform: &str) -> Result<ResolvedImage> {
        let source = DaemonReference::parse(reference)?;
        let requested = Platform::from_str(platform)?;
        let id = match source.image_id() {
            Some(id) => id.to_owned(),
            None => self.lookup_daemon_image_id(&source.name).await?,
        };
        let _guard = self.inner.operations.lock(&format!("daemon:{id}")).await;
        let pinned = format!("{DAEMON}{id}");
        let memo_dir = self.root().join("daemon");
        self.ensure_daemon_dir(&memo_dir)?;
        // The recorded form is skopeo's conversion: keyed by skopeo's version
        // (an upgrade may marshal it differently) and by how layers are
        // relabelled (v2).
        let skopeo = self.tool_version("/usr/bin/skopeo").await?;
        let memo = memo_dir.join(memo_name(&id, &skopeo));
        if let Ok(saved) = read_json_nofollow::<ResolvedImage>(&memo)
            && validate_resolved(&saved).is_ok()
            && saved.pinned_reference == pinned
            && saved.platform == requested
        {
            return Ok(ResolvedImage {
                source_reference: source.reference(),
                ..saved
            });
        }
        // skopeo rewrites a Docker image's manifest and config when it
        // converts them to OCI, as materialize does; resolve the converted
        // form, so the copy materialize makes verifies against it.
        let (raw, config_raw) = self.convert_daemon(&pinned, &requested).await?;
        let digest = sha256_digest(&raw);
        let document: ManifestDocument =
            serde_json::from_slice(&raw).context("parse local image manifest")?;
        document.validate_version()?;
        ensure!(!document.is_index(), "a local image resolved to an index");
        let (config_blob, layers) = document.image_parts()?;
        verify_bytes(&config_raw, &config_blob)?;
        let selected = config_platform(requested, &config_raw)?;
        let (config, diff_ids) = parse_config(&config_raw, &selected, layers.len())?;
        let resolved = ResolvedImage {
            source_reference: source.reference(),
            pinned_reference: pinned,
            digest,
            platform: selected,
            config_digest: config_blob.digest,
            layers,
            diff_ids,
            config,
            manifest_json: String::from_utf8(raw)?,
            config_json: String::from_utf8(config_raw)?,
        };
        validate_resolved(&resolved)?;
        let _ = fs::remove_file(&memo);
        write_json_new(&memo, &resolved)?;
        Ok(resolved)
    }

    async fn lookup_daemon_image_id(&self, name: &str) -> Result<String> {
        #[cfg(test)]
        if let Some(hook) = self.inner.hooks.as_ref().and_then(|h| h.daemon_id.as_ref()) {
            return hook(name).await;
        }
        daemon_image_id(name).await
    }

    fn ensure_daemon_dir(&self, memo_dir: &Path) -> Result<()> {
        #[cfg(test)]
        if self.inner.hooks.is_some() {
            fs::create_dir_all(memo_dir)?;
            return Ok(());
        }
        ensure_private_dir(memo_dir)
    }

    /// The OCI manifest and config skopeo produces for a local image: copied
    /// into a private scratch layout that is removed afterwards.
    async fn convert_daemon(
        &self,
        pinned: &str,
        platform: &Platform,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        #[cfg(test)]
        if let Some(hook) = self
            .inner
            .hooks
            .as_ref()
            .and_then(|h| h.convert_daemon.as_ref())
        {
            return hook(pinned, platform).await;
        }
        let scratch = self
            .root()
            .join("staging")
            .join(format!("daemon-{}", Uuid::new_v4()));
        ensure_private_dir(&scratch)?;
        // Removed however this ends: an error, or the future dropped.
        let _scratch = Scratch(scratch.clone());
        async {
            let layout = scratch.join("oci");
            let mut args = skopeo_platform_args(platform);
            args.extend(
                [
                    "copy",
                    "--format",
                    "oci",
                    "--dest-oci-accept-uncompressed-layers",
                ]
                .map(OsString::from),
            );
            args.push(pinned.into());
            args.push(format!("oci:{}:base", transport_path(&layout)?).into());
            run_command("/usr/bin/skopeo", &args, IMAGE_TIMEOUT).await?;
            relabel_uncompressed_layers(&layout)?;
            let index: ManifestDocument =
                serde_json::from_slice(&read_small_file(&layout.join("index.json"))?)?;
            let descriptor = index
                .manifests
                .as_ref()
                .and_then(|m| m.first())
                .context("converted local image has no manifest")?;
            let blob = |digest: &str| -> Result<Vec<u8>> {
                validate_sha256(digest)?;
                let hex = digest.trim_start_matches("sha256:");
                read_small_file(&layout.join("blobs/sha256").join(hex))
            };
            let manifest = blob(&descriptor.blob.digest)?;
            ensure!(
                sha256_digest(&manifest) == descriptor.blob.digest,
                "converted manifest digest mismatch"
            );
            let document: ManifestDocument = serde_json::from_slice(&manifest)?;
            let (config, _) = document.image_parts()?;
            let config = blob(&config.digest)?;
            Ok::<_, anyhow::Error>((manifest, config))
        }
        .await
    }

    async fn resolve_remote(
        &self,
        source: &RegistryReference,
        requested: &Platform,
    ) -> Result<ResolvedImage> {
        let requested = requested.clone();
        let mut current = source.normalized.clone();
        let mut expected = source.digest.clone();
        let mut expected_size = None;
        let mut selected_platform = requested.clone();
        for _ in 0..4 {
            let raw = self.inspect(&current, &requested, false).await?;
            let digest = sha256_digest(&raw);
            if let Some(expected) = &expected {
                ensure!(
                    &digest == expected,
                    "registry manifest digest verification failed"
                );
            }
            if let Some(expected_size) = expected_size {
                ensure!(
                    raw.len() as u64 == expected_size,
                    "registry manifest descriptor size mismatch"
                );
            }
            let document: ManifestDocument =
                serde_json::from_slice(&raw).context("parse image manifest/index")?;
            document.validate_version()?;
            if document.is_index() {
                let descriptor = select_platform(&document, &requested)?;
                expected = Some(descriptor.blob.digest.clone());
                expected_size = Some(descriptor.blob.size);
                current = format!("{}@{}", source.repository, descriptor.blob.digest);
                selected_platform = descriptor
                    .platform
                    .clone()
                    .context("selected manifest lacks platform")?;
                continue;
            }
            let (config_blob, layers) = document.image_parts()?;
            let pinned_reference = format!("{}@{digest}", source.repository);
            let config_raw = self.inspect(&pinned_reference, &requested, true).await?;
            verify_bytes(&config_raw, &config_blob)?;
            let selected_platform = config_platform(selected_platform, &config_raw)?;
            let (config, diff_ids) = parse_config(&config_raw, &selected_platform, layers.len())?;
            let resolved = ResolvedImage {
                source_reference: source.normalized.clone(),
                pinned_reference,
                digest,
                platform: selected_platform,
                config_digest: config_blob.digest,
                layers,
                diff_ids,
                config,
                manifest_json: String::from_utf8(raw)?,
                config_json: String::from_utf8(config_raw)?,
            };
            validate_resolved(&resolved)?;
            return Ok(resolved);
        }
        bail!("OCI index nesting exceeds supported limit")
    }

    /// Fetches only the frozen reference, verifies blobs, uses umoci to apply
    /// OCI whiteouts/opaque directories, sanitizes host metadata, then seals and
    /// atomically publishes the cache entry. Image programs/hooks never run.
    pub async fn materialize(&self, resolved: &ResolvedImage) -> Result<BaseImage> {
        self.require_root()?;
        self.ensure_btrfs()?;
        validate_resolved(resolved)?;
        let id = cache_id(resolved);
        if let Ok(base) = self.load_base(&id, Some(resolved)) {
            return Ok(base);
        }
        let _guard = self.inner.operations.lock(&format!("base:{id}")).await;
        if let Ok(base) = self.load_base(&id, Some(resolved)) {
            return Ok(base);
        }
        self.build_base(&id, resolved).await
    }

    async fn build_base(&self, id: &str, resolved: &ResolvedImage) -> Result<BaseImage> {
        #[cfg(test)]
        if let Some(hook) = self
            .inner
            .hooks
            .as_ref()
            .and_then(|h| h.build_base.as_ref())
        {
            return hook(id, resolved).await;
        }
        let destination = self.root().join("bases").join(id);
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                self.seal_published(id).await?;
                return self.load_base(id, Some(resolved));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        ensure_absent(&destination)?;
        let stage = self
            .root()
            .join("staging")
            .join(format!("base-{}", Uuid::new_v4()));
        btrfs_create(&stage).await?;
        // umoci may preserve arbitrary ownership *within* rootfs, but nothing in
        // the sandbox can reach its enclosing root-owned subvolume directory.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o700))?;
        let result = async {
            let layout = stage.join("oci");
            let copy = copy_arguments(resolved, &layout)?;
            run_command("/usr/bin/skopeo", &copy, IMAGE_TIMEOUT).await?;
            if resolved.pinned_reference.starts_with(DAEMON) {
                relabel_uncompressed_layers(&layout)?;
            }
            let verified_path = layout.clone();
            let frozen = resolved.clone();
            let oci_manifest_digest =
                tokio::task::spawn_blocking(move || verify_layout(&verified_path, &frozen))
                    .await??;
            let bundle = stage.join("bundle");
            let unpack = unpack_arguments(&layout, &bundle)?;
            let unpacker_version = self.tool_version("/usr/bin/umoci").await?;
            run_command("/usr/bin/umoci", &unpack, IMAGE_TIMEOUT).await?;
            let unpacked = bundle.join("rootfs");
            let sanitize_path = unpacked.clone();
            let special =
                tokio::task::spawn_blocking(move || sanitize_rootfs(&sanitize_path)).await??;
            if !special.is_empty() {
                write_json_new(&stage.join(GUEST_MODES), &special)?;
            }
            ensure_no_nested_subvolumes(&stage)?;
            let uuid = btrfs_uuid(&stage)?;
            let base = BaseImage {
                id: id.to_owned(),
                rootfs: destination.join("bundle/rootfs"),
                uuid,
                materialization_profile: MATERIALIZATION_PROFILE.into(),
                oci_manifest_digest,
                unpacker_version,
                resolved: resolved.clone(),
            };
            write_json_new(&stage.join("base.json"), &base)?;
            // Btrfs refuses to rename a read-only subvolume (EROFS: the move
            // rewrites its `..`), so publish the complete writable subvolume
            // atomically and seal it in place. base.json, written before the
            // rename, marks it complete; load_base never accepts it until
            // sealed, and seal_published finishes a crash in between.
            btrfs_sync(&stage).await?;
            publish_directory(&stage, &destination)?;
            self.seal_published(id).await?;
            self.load_base(id, Some(resolved))
        }
        .await;
        if result.is_err()
            && let Some(id) = resolved.pinned_reference.strip_prefix(DAEMON)
        {
            // A local image's memo no longer matches its export: forget it, so
            // the next reservation resolves the image afresh.
            forget_daemon_memos(&self.root().join("daemon"), id);
        }
        result.with_context(|| {
            format!(
                "materialize {} (staging {}; retained on failure)",
                resolved.pinned_reference,
                stage.display()
            )
        })
    }

    /// Reopens a serialized cache handle after a host crash. It verifies path,
    /// local subvolume UUID, immutable profile and content-bound saved metadata.
    pub async fn reopen(&self, base: &BaseImage) -> Result<BaseImage> {
        validate_base_id(&base.id)?;
        validate_uuid(&base.uuid)?;
        let _guard = self
            .inner
            .operations
            .lock(&format!("base:{}", base.id))
            .await;
        let actual = self.load_base(&base.id, Some(&base.resolved))?;
        ensure!(
            base.uuid == actual.uuid
                && base.rootfs == actual.rootfs
                && base.materialization_profile == actual.materialization_profile
                && base.oci_manifest_digest == actual.oci_manifest_digest,
            "base cache handle identity mismatch"
        );
        Ok(actual)
    }

    /// Seals a published base left writable by a crash between publication and
    /// sealing. Only this service writes below `bases/`, and only complete,
    /// verified, sanitized stages (with base.json bound to their UUID) are ever
    /// renamed there; nothing mounts a base before load_base accepts it sealed.
    async fn seal_published(&self, id: &str) -> Result<()> {
        require_root()?;
        validate_base_id(id)?;
        let path = self.root().join("bases").join(id);
        validate_owned_directory(&path, true)?;
        if stamp_path(&path)?.readonly {
            return Ok(());
        }
        let base: BaseImage = read_json_nofollow(&path.join("base.json"))?;
        ensure!(
            base.id == id
                && cache_id(&base.resolved) == id
                && base.rootfs == path.join("bundle/rootfs")
                && btrfs_uuid(&path)? == base.uuid,
            "unsealed base cache identity mismatch"
        );
        ensure_no_nested_subvolumes(&path)?;
        // Idempotent; cheap insurance that the sealed tree is the sanitized one.
        let rootfs = base.rootfs.clone();
        tokio::task::spawn_blocking(move || sanitize_rootfs(&rootfs)).await??;
        btrfs_set_readonly(&path).await
    }

    fn load_base(&self, id: &str, expected: Option<&ResolvedImage>) -> Result<BaseImage> {
        #[cfg(test)]
        if let Some(hook) = self.inner.hooks.as_ref().and_then(|h| h.load_base.as_ref()) {
            return hook(id, expected);
        }
        require_root()?;
        validate_base_id(id)?;
        let path = self.root().join("bases").join(id);
        validate_owned_directory(&path, true)?;
        let stamp = stamp_path(&path)?;
        ensure!(stamp.readonly, "base cache is not immutable");
        let cached = lock(&self.inner.verified).get(id).cloned();
        let base = match cached {
            Some((base, seen)) if seen == stamp && base.uuid == stamp.uuid.to_string() => {
                // Mounts are not subvolume changes: still refuse one over the
                // rootfs. Path components inside the sealed tree cannot change.
                ensure!(
                    !crate::storage::has_mount_below(&base.rootfs)?,
                    "immutable base contains a host mount"
                );
                base
            }
            _ => {
                let base = self.verify_base(id, &path)?;
                lock(&self.inner.verified).insert(id.to_owned(), (base.clone(), stamp));
                base
            }
        };
        if let Some(expected) = expected {
            ensure!(
                same_content(&base.resolved, expected),
                "cached image does not match frozen dependencies"
            );
        }
        Ok(base)
    }

    fn verify_base(&self, id: &str, path: &Path) -> Result<BaseImage> {
        let base: BaseImage = read_json_nofollow(&path.join("base.json"))?;
        validate_resolved(&base.resolved)?;
        ensure!(
            base.id == id && cache_id(&base.resolved) == id,
            "base cache identity mismatch"
        );
        ensure!(
            base.materialization_profile == MATERIALIZATION_PROFILE,
            "incompatible base materialization profile"
        );
        ensure!(
            base.rootfs == path.join("bundle/rootfs"),
            "base rootfs path mismatch"
        );
        validate_sha256(&base.oci_manifest_digest)?;
        validate_uuid(&base.uuid)?;
        ensure!(btrfs_uuid(path)? == base.uuid, "base Btrfs UUID mismatch");
        ensure!(
            immutable_subvolume(&base.rootfs)? == path,
            "base rootfs crosses a subvolume boundary"
        );
        Ok(base)
    }

    async fn inspect(&self, reference: &str, platform: &Platform, config: bool) -> Result<Vec<u8>> {
        #[cfg(test)]
        if let Some(hook) = self.inner.hooks.as_ref().and_then(|h| h.inspect.as_ref()) {
            return hook(reference, platform, config).await;
        }
        let mut args = skopeo_platform_args(platform);
        args.extend(["inspect", "--raw", "--tls-verify=true"].map(OsString::from));
        if config {
            args.push("--config".into());
        }
        args.push(format!("docker://{reference}").into());
        run_command("/usr/bin/skopeo", &args, IMAGE_TIMEOUT).await
    }

    async fn tool_version(&self, program: &str) -> Result<String> {
        #[cfg(test)]
        if let Some(hook) = self
            .inner
            .hooks
            .as_ref()
            .and_then(|h| h.tool_version.as_ref())
        {
            return hook(program).await;
        }
        let bytes = run_command(program, &["--version".into()], Duration::from_secs(30)).await?;
        let version = String::from_utf8(bytes)?.trim().to_owned();
        ensure!(!version.is_empty(), "host tool returned no version");
        Ok(version)
    }
}

/// skopeo's transport for the host's Docker engine.
pub const DAEMON: &str = "docker-daemon:";
const DOCKER_SOCKET: &str = "/var/run/docker.sock";

/// `docker-daemon:NAME[:TAG]` or, pinned, `docker-daemon:sha256:<image ID>`.
#[derive(Debug, PartialEq, Eq)]
struct DaemonReference {
    name: String,
}

impl DaemonReference {
    fn parse(reference: &str) -> Result<Self> {
        let name = reference
            .strip_prefix(DAEMON)
            .context("not a docker-daemon: reference")?;
        ensure!(
            !name.is_empty()
                && name.len() <= 256
                && !name.starts_with(['-', '/', '.', ':'])
                && !name.contains("..")
                && !name.contains("//")
                && name.bytes().all(|b| b.is_ascii_alphanumeric()
                    || matches!(b, b'.' | b'_' | b'-' | b'/' | b':' | b'@')),
            "invalid local image name {name:?}"
        );
        if let Some(id) = name.strip_prefix("sha256:") {
            ensure!(
                id.len() == 64
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "invalid local image ID"
            );
        }
        Ok(Self { name: name.into() })
    }

    fn image_id(&self) -> Option<&str> {
        self.name
            .starts_with("sha256:")
            .then_some(self.name.as_str())
    }

    fn reference(&self) -> String {
        format!("{DAEMON}{}", self.name)
    }
}

/// The resolution memo of a local image ID under a skopeo version.
fn memo_name(id: &str, skopeo: &str) -> String {
    let tool = format!("{:x}", Sha256::digest(skopeo.as_bytes()));
    format!(
        "v2-{}-{}.json",
        &tool[..12],
        id.trim_start_matches("sha256:")
    )
}

/// Remove every memo of a local image ID (any skopeo version) from the memo
/// directory: exactly the names `memo_name` gives that ID.
fn forget_daemon_memos(memos: &Path, id: &str) {
    let suffix = format!("-{}.json", id.trim_start_matches("sha256:"));
    let Ok(entries) = fs::read_dir(memos) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("v2-") && n.ends_with(&suffix))
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// A local image's export scratch, removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Exports a previous process left behind (a crash or restart during
/// `docker save`). Only `daemon-<uuid>` directories, never followed; the
/// store lock is held, so none is in use.
fn sweep_daemon_scratch(staging: &Path) {
    let Ok(entries) = fs::read_dir(staging) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|n| n.strip_prefix("daemon-")) else {
            continue;
        };
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir && Uuid::parse_str(id).is_ok() {
            eprintln!(
                "deleting interrupted local image export {}",
                entry.path().display()
            );
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// skopeo labels a local image's layers gzip even when the engine (with the
/// containerd image store) exports them uncompressed. Relabel each layer whose
/// bytes are not gzip as an uncompressed tar, so umoci can unpack it. The
/// rewrite is deterministic: resolution and materialization agree on the
/// resulting manifest digest.
fn relabel_uncompressed_layers(layout: &Path) -> Result<()> {
    let index_path = layout.join("index.json");
    let mut index: serde_json::Value = serde_json::from_slice(&read_small_file(&index_path)?)?;
    let blobs = layout.join("blobs/sha256");
    let descriptor = index["manifests"]
        .get_mut(0)
        .context("OCI layout has no manifest")?;
    let digest = descriptor["digest"]
        .as_str()
        .context("manifest digest")?
        .to_owned();
    validate_sha256(&digest)?;
    let mut manifest: serde_json::Value = serde_json::from_slice(&read_small_file(
        &blobs.join(digest.trim_start_matches("sha256:")),
    )?)?;
    let mut changed = false;
    for layer in manifest["layers"].as_array_mut().into_iter().flatten() {
        if layer["mediaType"] != "application/vnd.oci.image.layer.v1.tar+gzip" {
            continue;
        }
        let blob = layer["digest"].as_str().context("layer digest")?.to_owned();
        validate_sha256(&blob)?;
        let mut magic = [0u8; 2];
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(blobs.join(blob.trim_start_matches("sha256:")))?;
        file.read_exact(&mut magic)?;
        if magic != [0x1f, 0x8b] {
            layer["mediaType"] = "application/vnd.oci.image.layer.v1.tar".into();
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&manifest)?;
    let new_digest = sha256_digest(&bytes);
    fs::write(blobs.join(new_digest.trim_start_matches("sha256:")), &bytes)?;
    descriptor["digest"] = new_digest.into();
    descriptor["size"] = bytes.len().into();
    fs::write(&index_path, serde_json::to_vec(&index)?)?;
    fs::remove_file(blobs.join(digest.trim_start_matches("sha256:")))?;
    Ok(())
}

/// The image ID of a local image, from the Docker engine's API on its
/// root-owned socket (no `docker save`).
async fn daemon_image_id(name: &str) -> Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::UnixStream::connect(DOCKER_SOCKET)
        .await
        .with_context(|| format!("connect to the host's Docker engine at {DOCKER_SOCKET}"))?;
    ensure!(
        stream.peer_cred()?.uid() == 0,
        "{DOCKER_SOCKET} is not served by root"
    );
    let request = format!("GET /images/{name}/json HTTP/1.0\r\nHost: docker\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        (&mut stream)
            .take(MAX_JSON_BYTES)
            .read_to_end(&mut response),
    )
    .await
    .context("the Docker engine did not answer")??;
    let text = String::from_utf8_lossy(&response);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .context("invalid Docker engine response")?;
    let status = head.split_whitespace().nth(1).unwrap_or_default();
    if status == "404" {
        return Err(crate::error::fault(
            crate::error::Code::NotFound,
            format!("the host's Docker engine has no image {name}"),
        ));
    }
    ensure!(
        status == "200",
        "Docker engine image lookup failed: {}",
        head.lines().next().unwrap_or_default()
    );
    let image: serde_json::Value = serde_json::from_str(body).context("decode Docker image")?;
    let id = image["Id"]
        .as_str()
        .context("Docker image without Id")?
        .to_owned();
    DaemonReference::parse(&format!("{DAEMON}{id}"))?
        .image_id()
        .context("Docker image ID is not sha256")?;
    Ok(id)
}

#[derive(Clone, Debug)]
struct RegistryReference {
    normalized: String,
    repository: String,
    digest: Option<String>,
}

impl RegistryReference {
    fn parse(reference: &str) -> Result<Self> {
        let value = reference.strip_prefix("docker://").unwrap_or(reference);
        ensure!(
            ![
                "containers-storage:",
                "dir:",
                "docker-archive:",
                "docker-daemon:",
                "oci:",
                "oci-archive:",
                "tarball:",
                "sif:"
            ]
            .iter()
            .any(|prefix| value.starts_with(prefix)),
            "only registry references are accepted, not local image transports"
        );
        ensure!(
            !value.is_empty() && value.len() <= 512 && value.is_ascii(),
            "invalid registry reference length/encoding"
        );
        ensure!(
            !value.contains("://")
                && value.bytes().all(|b| b.is_ascii_alphanumeric()
                    || matches!(b, b'.' | b'_' | b'-' | b'/' | b':' | b'@')),
            "only Docker/OCI registry references are accepted (no credentials, transports or whitespace)"
        );
        let (name, digest) = match value.split_once('@') {
            Some((name, digest)) => {
                validate_sha256(digest)?;
                (name, Some(digest.to_owned()))
            }
            None => (value, None),
        };
        let last_slash = name.rfind('/');
        let tag_separator = name
            .rfind(':')
            .filter(|colon| last_slash.is_none_or(|slash| *colon > slash));
        let (name, tag) = match tag_separator {
            Some(colon) => {
                let tag = &name[colon + 1..];
                ensure!(
                    !tag.is_empty()
                        && tag.len() <= 128
                        && !tag.starts_with('.')
                        && !tag.starts_with('-'),
                    "invalid image tag"
                );
                ensure!(
                    tag.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')),
                    "invalid image tag"
                );
                (&name[..colon], Some(tag))
            }
            None => (name, None),
        };
        let first = name.split('/').next().context("missing image name")?;
        let has_registry = name.contains('/')
            && (first.contains('.') || first.contains(':') || first == "localhost");
        let (registry, image) = if has_registry {
            name.split_once('/').context("missing repository")?
        } else {
            ("docker.io", name)
        };
        validate_registry(registry)?;
        ensure!(!image.is_empty(), "missing repository");
        for segment in image.split('/') {
            ensure!(
                !segment.is_empty() && segment != "." && segment != "..",
                "invalid repository path"
            );
            ensure!(
                segment.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'_' | b'-')),
                "repository names must be lowercase ASCII"
            );
            ensure!(
                segment.as_bytes()[0].is_ascii_alphanumeric()
                    && segment.as_bytes()[segment.len() - 1].is_ascii_alphanumeric(),
                "invalid repository component"
            );
        }
        let image = if registry == "docker.io" && !image.contains('/') {
            format!("library/{image}")
        } else {
            image.to_owned()
        };
        let repository = format!("{registry}/{image}");
        let normalized = match &digest {
            Some(digest) => format!("{repository}@{digest}"),
            None => format!("{repository}:{}", tag.unwrap_or("latest")),
        };
        Ok(Self {
            normalized,
            repository,
            digest,
        })
    }
}

fn validate_registry(registry: &str) -> Result<()> {
    let (host, port) = match registry.split_once(':') {
        Some((host, port)) => (
            host,
            Some(port.parse::<u16>().context("invalid registry port")?),
        ),
        None => (registry, None),
    };
    ensure!(
        !host.is_empty() && port != Some(0),
        "invalid registry host/port"
    );
    ensure!(
        host.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-'),
        "invalid registry hostname"
    );
    ensure!(
        host.split('.')
            .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-')),
        "invalid registry hostname"
    );
    Ok(())
}

#[derive(Clone, Debug, Deserialize)]
struct ManifestDescriptor {
    #[serde(flatten)]
    blob: ImageBlob,
    #[serde(default)]
    platform: Option<Platform>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct ManifestDocument {
    #[serde(rename = "schemaVersion")]
    schema_version: u32,
    #[serde(rename = "mediaType", default)]
    media_type: String,
    #[serde(default)]
    config: Option<ImageBlob>,
    #[serde(default)]
    layers: Option<Vec<ImageBlob>>,
    #[serde(default)]
    manifests: Option<Vec<ManifestDescriptor>>,
    #[serde(rename = "artifactType", default)]
    artifact_type: Option<String>,
}

impl ManifestDocument {
    fn validate_version(&self) -> Result<()> {
        ensure!(
            self.schema_version == 2 && self.artifact_type.is_none(),
            "only schema-2 container images are supported (not artifacts/schema-1)"
        );
        Ok(())
    }

    fn is_index(&self) -> bool {
        self.manifests.is_some()
    }

    fn image_parts(&self) -> Result<(ImageBlob, Vec<ImageBlob>)> {
        self.validate_version()?;
        ensure!(
            self.manifests.is_none()
                && matches!(
                    self.media_type.as_str(),
                    "" | OCI_MANIFEST | DOCKER_MANIFEST
                ),
            "unsupported image manifest media type"
        );
        let config = self
            .config
            .clone()
            .context("manifest has no image config")?;
        validate_blob(&config)?;
        ensure!(
            matches!(config.media_type.as_str(), OCI_CONFIG | DOCKER_CONFIG)
                && config.size <= MAX_JSON_BYTES,
            "unsupported/oversized image configuration"
        );
        let layers = self
            .layers
            .clone()
            .context("manifest has no image layers")?;
        ensure!(layers.len() <= MAX_LAYERS, "too many image layers");
        let mut size = 0_u64;
        for layer in &layers {
            validate_blob(layer)?;
            ensure!(
                matches!(
                    layer.media_type.as_str(),
                    "application/vnd.oci.image.layer.v1.tar"
                        | "application/vnd.oci.image.layer.v1.tar+gzip"
                        | "application/vnd.oci.image.layer.v1.tar+zstd"
                        | "application/vnd.docker.image.rootfs.diff.tar"
                        | "application/vnd.docker.image.rootfs.diff.tar.gzip"
                ),
                "unsupported/foreign/encrypted OCI layer type"
            );
            size = size
                .checked_add(layer.size)
                .context("image layer size overflow")?;
        }
        ensure!(
            size <= MAX_COMPRESSED_BYTES,
            "image compressed size exceeds the materialization limit"
        );
        Ok((config, layers))
    }
}

fn select_platform<'a>(
    document: &'a ManifestDocument,
    requested: &Platform,
) -> Result<&'a ManifestDescriptor> {
    document.validate_version()?;
    ensure!(
        matches!(document.media_type.as_str(), OCI_INDEX | DOCKER_INDEX),
        "unsupported image index media type"
    );
    let matches = document
        .manifests
        .as_ref()
        .context("index has no manifests")?
        .iter()
        .filter(|descriptor| {
            descriptor.platform.as_ref().is_some_and(|platform| {
                platform.os == requested.os
                    && platform.architecture == requested.architecture
                    && requested
                        .variant
                        .as_ref()
                        .is_none_or(|variant| platform.variant.as_ref() == Some(variant))
            })
        })
        .collect::<Vec<_>>();
    ensure!(
        matches.len() == 1,
        "platform {requested} is absent or ambiguous in the image index; specify a variant"
    );
    let selected = matches[0];
    validate_blob(&selected.blob)?;
    ensure!(
        matches!(
            selected.blob.media_type.as_str(),
            OCI_MANIFEST | DOCKER_MANIFEST | OCI_INDEX | DOCKER_INDEX
        ),
        "unsupported platform manifest media type"
    );
    Ok(selected)
}

/// The platform to verify an image config against: `selected` (requested, or
/// picked from an index), whose variant the config may fill in but never
/// replace; parse_config then refuses a config whose variant differs.
fn config_platform(selected: Platform, config_raw: &[u8]) -> Result<Platform> {
    if selected.variant.is_some() {
        return Ok(selected);
    }
    let raw: RawImageConfig =
        serde_json::from_slice(config_raw).context("parse OCI image config")?;
    Ok(Platform {
        variant: raw.variant,
        ..selected
    })
}

#[derive(Deserialize)]
struct RawImageConfig {
    architecture: String,
    os: String,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    config: Option<RawApplicationConfig>,
    rootfs: RawRootfs,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawApplicationConfig {
    entrypoint: Option<Vec<String>>,
    cmd: Option<Vec<String>>,
    env: Option<Vec<String>>,
    working_dir: Option<String>,
    user: Option<String>,
    stop_signal: Option<String>,
    volumes: Option<BTreeMap<String, serde_json::Value>>,
}

#[derive(Deserialize)]
struct RawRootfs {
    #[serde(rename = "type")]
    kind: String,
    diff_ids: Vec<String>,
}

fn parse_config(
    bytes: &[u8],
    platform: &Platform,
    layer_count: usize,
) -> Result<(ImageConfig, Vec<String>)> {
    ensure!(
        bytes.len() as u64 <= MAX_JSON_BYTES,
        "image config exceeds limit"
    );
    let raw: RawImageConfig = serde_json::from_slice(bytes).context("parse OCI image config")?;
    ensure!(
        raw.os == platform.os && raw.architecture == platform.architecture,
        "image config platform differs from requested/selected platform"
    );
    if let Some(variant) = &raw.variant {
        ensure!(
            platform
                .variant
                .as_ref()
                .is_none_or(|requested| requested == variant),
            "image config variant mismatch"
        );
    }
    ensure!(
        raw.rootfs.kind == "layers" && raw.rootfs.diff_ids.len() == layer_count,
        "image rootfs diff_ids do not match the manifest layers"
    );
    for digest in &raw.rootfs.diff_ids {
        validate_sha256(digest)?;
    }
    let config = raw.config.unwrap_or_default();
    ensure!(
        config.volumes.as_ref().is_none_or(BTreeMap::is_empty),
        "image-declared volumes are unsupported until they have an explicit capture policy"
    );
    let result = ImageConfig {
        entrypoint: config.entrypoint.unwrap_or_default(),
        cmd: config.cmd.unwrap_or_default(),
        env: config.env.unwrap_or_default(),
        working_dir: config.working_dir.unwrap_or_default(),
        user: config.user.unwrap_or_default(),
        stop_signal: config.stop_signal,
    };
    for value in result
        .entrypoint
        .iter()
        .chain(&result.cmd)
        .chain(&result.env)
        .chain([&result.working_dir, &result.user])
        .chain(result.stop_signal.iter())
    {
        ensure!(!value.contains('\0'), "NUL in OCI application config");
    }
    for env in &result.env {
        let (key, _) = env
            .split_once('=')
            .context("image environment entry has no '='")?;
        ensure!(!key.is_empty(), "empty image environment key");
    }
    if !result.working_dir.is_empty() {
        ensure!(
            result.working_dir.starts_with('/'),
            "image working directory must be absolute"
        );
        ensure!(
            !result
                .working_dir
                .split('/')
                .any(|part| part == "." || part == ".."),
            "image working directory contains traversal"
        );
    }
    Ok((result, raw.rootfs.diff_ids))
}

fn validate_resolved(resolved: &ResolvedImage) -> Result<()> {
    if resolved.pinned_reference.starts_with(DAEMON) {
        DaemonReference::parse(&resolved.source_reference)?;
        let pinned = DaemonReference::parse(&resolved.pinned_reference)?;
        ensure!(
            pinned.image_id().is_some() && pinned.reference() == resolved.pinned_reference,
            "a local image is not pinned to its image ID"
        );
    } else {
        let source = RegistryReference::parse(&resolved.source_reference)?;
        let pinned = RegistryReference::parse(&resolved.pinned_reference)?;
        ensure!(
            pinned.repository == source.repository
                && pinned.digest.as_ref() == Some(&resolved.digest)
                && pinned.normalized == resolved.pinned_reference,
            "resolved image is not pinned to its selected manifest digest/repository"
        );
    }
    ensure!(
        Platform::from_str(&resolved.platform.to_string())? == resolved.platform,
        "invalid saved platform"
    );
    validate_sha256(&resolved.digest)?;
    ensure!(
        sha256_digest(resolved.manifest_json.as_bytes()) == resolved.digest,
        "saved manifest digest mismatch"
    );
    let manifest: ManifestDocument = serde_json::from_str(&resolved.manifest_json)?;
    let (config_blob, layers) = manifest.image_parts()?;
    ensure!(
        config_blob.digest == resolved.config_digest && layers == resolved.layers,
        "saved manifest dependencies mismatch"
    );
    verify_bytes(resolved.config_json.as_bytes(), &config_blob)?;
    let (config, diff_ids) = parse_config(
        resolved.config_json.as_bytes(),
        &resolved.platform,
        layers.len(),
    )?;
    ensure!(
        config == resolved.config && diff_ids == resolved.diff_ids,
        "saved image config metadata mismatch"
    );
    Ok(())
}

fn same_content(a: &ResolvedImage, b: &ResolvedImage) -> bool {
    a.digest == b.digest
        && a.platform == b.platform
        && a.config_digest == b.config_digest
        && a.layers == b.layers
        && a.diff_ids == b.diff_ids
        && a.config == b.config
        && a.manifest_json == b.manifest_json
        && a.config_json == b.config_json
}

fn cache_id(resolved: &ResolvedImage) -> String {
    cache_id_for(&resolved.digest, &resolved.platform)
}

fn cache_id_for(digest: &str, platform: &Platform) -> String {
    let mut hash = Sha256::new();
    hash.update(MATERIALIZATION_PROFILE.as_bytes());
    hash.update([0]);
    hash.update(digest.as_bytes());
    hash.update([0]);
    hash.update(platform.to_string().as_bytes());
    format!("{:x}", hash.finalize())
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn validate_base_id(id: &str) -> Result<()> {
    ensure!(
        id.len() == 64
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid immutable base cache ID"
    );
    Ok(())
}

fn validate_sha256(digest: &str) -> Result<()> {
    let hex = digest
        .strip_prefix("sha256:")
        .context("only sha256 OCI digests are supported")?;
    validate_base_id(hex)
}

fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn validate_blob(blob: &ImageBlob) -> Result<()> {
    validate_sha256(&blob.digest)?;
    ensure!(
        blob.urls.is_empty(),
        "external/foreign blob URLs are not accepted"
    );
    ensure!(blob.size > 0, "zero-length image blob");
    Ok(())
}

fn verify_bytes(bytes: &[u8], blob: &ImageBlob) -> Result<()> {
    validate_blob(blob)?;
    ensure!(
        bytes.len() as u64 == blob.size && sha256_digest(bytes) == blob.digest,
        "OCI blob digest/size verification failed: {}",
        blob.digest
    );
    Ok(())
}

fn skopeo_platform_args(platform: &Platform) -> Vec<OsString> {
    let mut args = vec![
        "--command-timeout".into(),
        "14m".into(),
        "--override-os".into(),
        platform.os.clone().into(),
        "--override-arch".into(),
        platform.architecture.clone().into(),
    ];
    if let Some(variant) = &platform.variant {
        args.extend(["--override-variant".into(), variant.clone().into()]);
    }
    args
}

fn transport_path(path: &Path) -> Result<&str> {
    validate_absolute(path)?;
    let text = path.to_str().context("OCI cache path must be UTF-8")?;
    ensure!(
        !text.chars().any(|c| c.is_control() || c == ':'),
        "unsafe OCI transport path"
    );
    Ok(text)
}

fn copy_arguments(resolved: &ResolvedImage, layout: &Path) -> Result<Vec<OsString>> {
    validate_resolved(resolved)?;
    let mut args = skopeo_platform_args(&resolved.platform);
    // Docker schema-2 -> OCI changes manifest media types, not authenticated
    // config/layer bytes. verify_layout checks those exact source dependencies.
    // --preserve-digests would prevent this necessary manifest conversion.
    args.extend(
        [
            "copy",
            "--format",
            "oci",
            "--dest-oci-accept-uncompressed-layers",
            "--retry-times",
            "2",
        ]
        .map(OsString::from),
    );
    if resolved.pinned_reference.starts_with(DAEMON) {
        args.push(resolved.pinned_reference.clone().into());
    } else {
        args.push("--src-tls-verify=true".into());
        args.push(format!("docker://{}", resolved.pinned_reference).into());
    }
    args.push(format!("oci:{}:base", transport_path(layout)?).into());
    Ok(args)
}

fn unpack_arguments(layout: &Path, bundle: &Path) -> Result<Vec<OsString>> {
    validate_absolute(bundle)?;
    Ok(vec![
        "unpack".into(),
        "--image".into(),
        format!("{}:base", transport_path(layout)?).into(),
        bundle.as_os_str().to_owned(),
    ])
}

fn read_small_file(path: &Path) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        // O_NONBLOCK: a FIFO planted in place of a metadata file must not hang
        // the root service in open(2).
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file() && file.metadata()?.len() <= MAX_JSON_BYTES,
        "invalid/oversized OCI metadata file"
    );
    let mut bytes = Vec::new();
    file.take(MAX_JSON_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_JSON_BYTES,
        "OCI metadata exceeds limit"
    );
    Ok(bytes)
}

fn verify_blob_file(layout: &Path, blob: &ImageBlob) -> Result<PathBuf> {
    validate_blob(blob)?;
    let name = blob
        .digest
        .strip_prefix("sha256:")
        .context("invalid blob digest")?;
    let path = layout.join("blobs/sha256").join(name);
    // Check intermediate directories too; O_NOFOLLOW on just the final file
    // would still permit a malicious blobs/sha256 symlink.
    for dir in [
        layout.to_owned(),
        layout.join("blobs"),
        layout.join("blobs/sha256"),
    ] {
        open_directory(&dir)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() == blob.size,
        "OCI blob size/type mismatch"
    );
    let mut hasher = Sha256::new();
    let mut buffer = [0; 128 * 1024];
    let mut length = 0_u64;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        length = length
            .checked_add(count as u64)
            .context("blob length overflow")?;
        ensure!(length <= blob.size, "OCI blob grew while verifying");
    }
    ensure!(
        length == blob.size && format!("sha256:{:x}", hasher.finalize()) == blob.digest,
        "OCI blob checksum mismatch: {}",
        blob.digest
    );
    Ok(path)
}

fn verify_layout(layout: &Path, resolved: &ResolvedImage) -> Result<String> {
    let layout_json: serde_json::Value =
        serde_json::from_slice(&read_small_file(&layout.join("oci-layout"))?)?;
    ensure!(
        layout_json["imageLayoutVersion"] == "1.0.0",
        "unsupported OCI image layout version"
    );
    let index: ManifestDocument =
        serde_json::from_slice(&read_small_file(&layout.join("index.json"))?)?;
    index.validate_version()?;
    let manifests = index
        .manifests
        .as_ref()
        .context("OCI layout has no index")?;
    ensure!(
        manifests.len() == 1,
        "OCI layout must contain exactly the pinned image"
    );
    let descriptor = &manifests[0];
    ensure!(
        descriptor
            .annotations
            .get("org.opencontainers.image.ref.name")
            .map(String::as_str)
            == Some("base"),
        "OCI materialization tag mismatch"
    );
    ensure!(
        descriptor.blob.media_type == OCI_MANIFEST && descriptor.blob.size <= MAX_JSON_BYTES,
        "materialized image is not an OCI manifest"
    );
    let manifest_path = verify_blob_file(layout, &descriptor.blob)?;
    // Hash the bytes actually parsed, not only the file as it was a moment ago.
    let manifest_raw = read_small_file(&manifest_path)?;
    verify_bytes(&manifest_raw, &descriptor.blob)?;
    let manifest: ManifestDocument = serde_json::from_slice(&manifest_raw)?;
    let (config, layers) = manifest.image_parts()?;
    ensure!(
        manifest.media_type == OCI_MANIFEST && config.media_type == OCI_CONFIG,
        "materialized image has non-OCI media types"
    );
    ensure!(
        config.digest == resolved.config_digest && layers.len() == resolved.layers.len(),
        "pulled image dependencies differ from the resolved manifest"
    );
    let config_path = verify_blob_file(layout, &config)?;
    let config_raw = read_small_file(&config_path)?;
    verify_bytes(&config_raw, &config)?;
    let (metadata, diff_ids) = parse_config(&config_raw, &resolved.platform, layers.len())?;
    ensure!(
        metadata == resolved.config
            && diff_ids == resolved.diff_ids
            && config_raw == resolved.config_json.as_bytes(),
        "pulled image config differs from frozen config"
    );
    for (actual, expected) in layers.iter().zip(&resolved.layers) {
        ensure!(
            actual.digest == expected.digest && actual.size == expected.size,
            "pulled layer differs from resolved digest/size"
        );
        verify_blob_file(layout, actual)?;
    }
    Ok(descriptor.blob.digest.clone())
}

struct TreeState {
    device: u64,
    entries: usize,
    // Every regular-file link must be accounted for inside rootfs. A hardlink
    // to another bundle/OCI file is forbidden, even within the staging subvolume.
    links: HashMap<(u64, u64), (u64, u64)>,
    /// Guest paths whose set-ID bits were stripped, with their image mode.
    special: Vec<(String, u32)>,
}

/// Beside `base.json` in a base: the set-ID modes sanitization stripped from
/// the host tree, by guest path. A runtime whose guest has its own kernel
/// (Firecracker) restores them inside its root image, never on the host.
pub const GUEST_MODES: &str = "guest-modes.json";

/// Strips set-ID bits and unsafe xattrs in place; the stripped modes, by
/// guest path.
fn sanitize_rootfs(path: &Path) -> Result<Vec<(String, u32)>> {
    let root = open_directory(path)?;
    let metadata = root.metadata()?;
    let mut state = TreeState {
        device: metadata.dev(),
        entries: 0,
        links: HashMap::new(),
        special: Vec::new(),
    };
    // Audit hardlinks before changing metadata: an escaping hardlink must
    // never cause even a chmod of its host target before rejection.
    sanitize_directory(&root, Path::new("/"), &mut state, 0, false)?;
    ensure!(
        state
            .links
            .values()
            .all(|(seen, expected)| seen == expected),
        "image contains a hardlink outside its rootfs"
    );
    if let Some(mode) = sanitize_fd(&root)? {
        state.special.push(("/".into(), mode));
    }
    state.entries = 0;
    state.links.clear();
    sanitize_directory(&root, Path::new("/"), &mut state, 0, true)?;
    root.sync_all()?;
    Ok(state.special)
}

fn sanitize_directory(
    directory: &File,
    path: &Path,
    state: &mut TreeState,
    depth: usize,
    mutate: bool,
) -> Result<()> {
    ensure!(
        depth <= MAX_TREE_DEPTH,
        "image directory nesting exceeds profile limit"
    );
    let fd_path = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
    for entry in fs::read_dir(&fd_path)? {
        let entry = entry?;
        state.entries += 1;
        ensure!(
            state.entries <= MAX_TREE_ENTRIES,
            "image file count exceeds profile limit"
        );
        let name = CString::new(entry.file_name().as_bytes())?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: a live directory fd, terminated name and writable stat buffer.
        ensure!(
            unsafe {
                libc::fstatat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    stat.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } == 0,
            "inspect unpacked image entry: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: fstatat succeeded and initialized the buffer.
        let stat = unsafe { stat.assume_init() };
        ensure!(
            stat.st_dev == state.device,
            "image crosses a filesystem boundary"
        );
        let kind = stat.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            // OCI symlinks (including absolute guest paths) are data. Never
            // resolve/chmod their targets on the host.
            if mutate {
                sanitize_symlink_xattrs(&fd_path.join(entry.file_name()))?;
            }
            continue;
        }
        ensure!(
            kind == libc::S_IFDIR || kind == libc::S_IFREG,
            "image contains a device, FIFO, socket or other special host file"
        );
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK
            | if kind == libc::S_IFDIR {
                libc::O_DIRECTORY
            } else {
                0
            };
        // SAFETY: valid directory/name; successful openat creates an owned fd.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        ensure!(
            fd >= 0,
            "open unpacked image entry: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: fd is a newly opened descriptor, not owned elsewhere.
        let file = unsafe { File::from_raw_fd(fd) };
        let actual = file.metadata()?;
        ensure!(
            actual.dev() == stat.st_dev && actual.ino() == stat.st_ino,
            "unpacked image entry identity changed"
        );
        let child = path.join(entry.file_name());
        if mutate && let Some(mode) = sanitize_fd(&file)? {
            state
                .special
                .push((child.to_string_lossy().into_owned(), mode));
        }
        if kind == libc::S_IFDIR {
            ensure!(
                actual.ino() != 256,
                "image contains a nested Btrfs subvolume"
            );
            sanitize_directory(&file, &child, state, depth + 1, mutate)?;
        } else {
            let links = state
                .links
                .entry((actual.dev(), actual.ino()))
                .or_insert((0, actual.nlink()));
            links.0 += 1;
            ensure!(links.1 == actual.nlink(), "image hardlink identity changed");
        }
    }
    Ok(())
}

fn unsafe_xattr(name: &[u8]) -> bool {
    name.starts_with(b"security.")
        || name.starts_with(b"trusted.")
        || name.starts_with(b"user.overlay.")
}

/// The image mode it had, when set-ID bits were stripped.
fn sanitize_fd(file: &File) -> Result<Option<u32>> {
    let metadata = file.metadata()?;
    let mut stripped = None;
    if metadata.mode() & 0o6000 != 0 {
        // SAFETY: a live fd and a valid permission mask. Keep ordinary file modes.
        ensure!(
            unsafe { libc::fchmod(file.as_raw_fd(), metadata.mode() & 0o1777) } == 0,
            "strip image set-ID bits: {}",
            std::io::Error::last_os_error()
        );
        stripped = Some(metadata.mode());
    }
    // SAFETY: a null buffer requests the xattr list length for a live fd.
    let length = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0) };
    if length < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EOPNOTSUPP) {
            return Ok(stripped);
        }
        return Err(error).context("list image xattrs");
    }
    ensure!(length <= 65536, "image xattr list exceeds limit");
    let mut names = vec![0_u8; length as usize];
    if length > 0 {
        // SAFETY: names is writable for the requested size.
        ensure!(
            unsafe { libc::flistxattr(file.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) }
                == length,
            "image xattr list changed"
        );
    }
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty() && unsafe_xattr(name))
    {
        let name = CString::new(name)?;
        // SAFETY: fd is live and name is terminated; no path is followed.
        ensure!(
            unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr()) } == 0,
            "strip unsafe image xattr: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(stripped)
}

fn sanitize_symlink_xattrs(path: &Path) -> Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: l* xattr APIs do not follow the final symlink; the parent is a
    // kernel fd path for an already-open image directory.
    let length = unsafe { libc::llistxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
    if length < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EOPNOTSUPP) {
            return Ok(());
        }
        return Err(error).context("list image symlink xattrs");
    }
    ensure!(length <= 65536, "image symlink xattr list exceeds limit");
    let mut names = vec![0_u8; length as usize];
    if length > 0 {
        // SAFETY: path is terminated and names has the requested writable size.
        ensure!(
            unsafe { libc::llistxattr(path.as_ptr(), names.as_mut_ptr().cast(), names.len()) }
                == length,
            "image symlink xattrs changed"
        );
    }
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty() && unsafe_xattr(name))
    {
        let name = CString::new(name)?;
        // SAFETY: path/name are terminated; lremovexattr never follows the link.
        ensure!(
            unsafe { libc::lremovexattr(path.as_ptr(), name.as_ptr()) } == 0,
            "strip image symlink xattr: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn resolved_fixture() -> ResolvedImage {
        let diff_id = format!("sha256:{}", "1".repeat(64));
        let config_json = serde_json::json!({
            "architecture":"amd64", "os":"linux",
            "rootfs":{"type":"layers","diff_ids":[diff_id]},
            "config":{"Entrypoint":["/bin/sh","-c"],"Cmd":["touch /host-should-never-run"],"Env":["PATH=/usr/bin:/bin"],"WorkingDir":"/workspace","User":"developer:developer","Healthcheck":{"Test":["CMD-SHELL","untrusted"]}}
        }).to_string();
        let layer = ImageBlob {
            media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
            digest: sha256_digest(b"layer-bytes-are-not-a-real-tar"),
            size: b"layer-bytes-are-not-a-real-tar".len() as u64,
            urls: vec![],
        };
        let config_blob = ImageBlob {
            media_type: OCI_CONFIG.into(),
            digest: sha256_digest(config_json.as_bytes()),
            size: config_json.len() as u64,
            urls: vec![],
        };
        let manifest_json = serde_json::json!({"schemaVersion":2,"mediaType":OCI_MANIFEST,"config":config_blob,"layers":[layer]}).to_string();
        let platform = Platform::from_str("linux/amd64").unwrap();
        let (config, diff_ids) = parse_config(config_json.as_bytes(), &platform, 1).unwrap();
        let digest = sha256_digest(manifest_json.as_bytes());
        ResolvedImage {
            source_reference: "registry.example/dev:mutable".into(),
            pinned_reference: format!("registry.example/dev@{digest}"),
            digest,
            platform,
            config_digest: config_blob.digest,
            layers: vec![layer],
            diff_ids,
            config,
            manifest_json,
            config_json,
        }
    }

    #[test]
    fn interrupted_local_exports_are_swept_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path();
        let stale = staging.join(format!("daemon-{}", Uuid::new_v4()));
        fs::create_dir_all(stale.join("oci/blobs")).unwrap();
        fs::write(stale.join("oci/blobs/x"), b"layer").unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep"), b"keep").unwrap();
        let link = staging.join(format!("daemon-{}", Uuid::new_v4()));
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let other = staging.join("base-123");
        fs::create_dir(&other).unwrap();
        let odd = staging.join("daemon-not-a-uuid");
        fs::create_dir(&odd).unwrap();
        sweep_daemon_scratch(staging);
        assert!(!stale.exists());
        assert!(other.exists() && odd.exists() && link.exists());
        assert!(outside.path().join("keep").exists());
        {
            let scratch = staging.join("daemon-scratch");
            fs::create_dir(&scratch).unwrap();
            let _guard = Scratch(scratch.clone());
            fs::write(scratch.join("partial"), b"x").unwrap();
        }
        assert!(!staging.join("daemon-scratch").exists());
    }

    #[test]
    fn local_images_are_named_or_pinned_by_image_id() {
        let named = DaemonReference::parse("docker-daemon:bruh-sandbox:dev").unwrap();
        assert_eq!(named.image_id(), None);
        assert_eq!(named.reference(), "docker-daemon:bruh-sandbox:dev");
        let id = format!("sha256:{}", "a".repeat(64));
        let pinned = DaemonReference::parse(&format!("docker-daemon:{id}")).unwrap();
        assert_eq!(pinned.image_id(), Some(id.as_str()));
        for bad in [
            "docker-daemon:",
            "docker-daemon:-x",
            "docker-daemon:../x",
            "docker-daemon:/abs",
            "docker-daemon:a b",
            "docker-daemon:sha256:abc",
            "docker-daemon:a?b",
            "bruh-sandbox:dev",
        ] {
            assert!(DaemonReference::parse(bad).is_err(), "{bad}");
        }
        // A skopeo upgrade starts a new memo rather than trusting the old one.
        let a = memo_name(&id, "skopeo version 1.20.0");
        assert_ne!(a, memo_name(&id, "skopeo version 1.21.0"));
        assert!(a.starts_with("v2-") && a.ends_with(&format!("-{}.json", "a".repeat(64))));
        // Other local transports stay refused.
        for bad in [
            "oci:/tmp/x",
            "docker-archive:/tmp/x.tar",
            "containers-storage:x",
        ] {
            assert!(RegistryReference::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn registry_references_are_normalized_without_alternate_transports() {
        assert_eq!(
            RegistryReference::parse("ubuntu:24.04").unwrap().normalized,
            "docker.io/library/ubuntu:24.04"
        );
        assert_eq!(
            RegistryReference::parse("org/dev").unwrap().normalized,
            "docker.io/org/dev:latest"
        );
        assert_eq!(
            RegistryReference::parse("localhost:5000/org/dev:tag")
                .unwrap()
                .repository,
            "localhost:5000/org/dev"
        );
        for value in [
            "",
            "oci:/tmp/image",
            "dir:/tmp/image",
            "docker-daemon:thing",
            "https://registry.example/dev",
            "registry.example/../escape",
            "registry.example/User",
            "registry.example/dev:tag;evil",
            "registry.example/dev\n",
            "user:password@registry.example/dev",
            "registry.example/dev@sha256:../escape",
        ] {
            assert!(RegistryReference::parse(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn platforms_are_explicit_and_ambiguous_indexes_fail_closed() {
        assert!(Platform::from_str("windows/amd64").is_err());
        assert!(Platform::from_str("linux/amd64/../../escape").is_err());
        let blob = serde_json::json!({"mediaType":OCI_MANIFEST,"digest":format!("sha256:{}", "1".repeat(64)),"size":123});
        let mut first = blob.clone();
        first["platform"] = serde_json::json!({"os":"linux","architecture":"arm64","variant":"v8"});
        let mut second = blob;
        second["platform"] =
            serde_json::json!({"os":"linux","architecture":"arm64","variant":"v9"});
        let index: ManifestDocument = serde_json::from_value(
            serde_json::json!({"schemaVersion":2,"mediaType":OCI_INDEX,"manifests":[first,second]}),
        )
        .unwrap();
        assert!(select_platform(&index, &Platform::from_str("linux/arm64").unwrap()).is_err());
        assert_eq!(
            select_platform(&index, &Platform::from_str("linux/arm64/v8").unwrap())
                .unwrap()
                .platform
                .as_ref()
                .unwrap()
                .variant
                .as_deref(),
            Some("v8")
        );
        assert!(select_platform(&index, &Platform::from_str("linux/amd64").unwrap()).is_err());
    }

    #[test]
    fn pull_plan_uses_only_the_frozen_digest_and_oci_aware_unpacker() {
        let resolved = resolved_fixture();
        validate_resolved(&resolved).unwrap();
        let args = copy_arguments(&resolved, Path::new("/pool/images/staging/id/oci")).unwrap();
        let args = args
            .iter()
            .map(|arg| arg.to_str().unwrap())
            .collect::<Vec<_>>();
        assert!(args.contains(&format!("docker://{}", resolved.pinned_reference).as_str()));
        assert!(!args.iter().any(|arg| arg.contains(":mutable")));
        assert!(!args.contains(&"--insecure-policy"));
        assert!(args.contains(&"--src-tls-verify=true"));
        let unpack = unpack_arguments(
            Path::new("/pool/images/staging/id/oci"),
            Path::new("/pool/images/staging/id/bundle"),
        )
        .unwrap();
        assert_eq!(
            unpack,
            [
                "unpack",
                "--image",
                "/pool/images/staging/id/oci:base",
                "/pool/images/staging/id/bundle"
            ]
            .map(OsString::from)
        );
        assert!(
            !unpack
                .iter()
                .any(|arg| arg.to_string_lossy().contains("host-should-never-run"))
        );
        assert!(unpack_arguments(Path::new("/pool/bad:tag"), Path::new("/pool/bundle")).is_err());
    }

    #[test]
    fn saved_resolution_is_bound_to_manifest_and_config_bytes() {
        let mut resolved = resolved_fixture();
        let restored: ResolvedImage =
            serde_json::from_str(&serde_json::to_string(&resolved).unwrap()).unwrap();
        assert_eq!(resolved, restored);
        validate_resolved(&restored).unwrap();
        resolved.config.user = "root".into();
        assert!(validate_resolved(&resolved).is_err());
        let mut resolved = restored.clone();
        resolved.pinned_reference = resolved.source_reference.clone();
        assert!(validate_resolved(&resolved).is_err());
        let mut resolved = restored;
        resolved.layers[0].digest = format!("sha256:{}", "2".repeat(64));
        assert!(validate_resolved(&resolved).is_err());
    }

    #[test]
    fn config_rejects_volumes_platform_mismatch_and_bad_diffids() {
        let fixture = resolved_fixture();
        let mut config: serde_json::Value = serde_json::from_str(&fixture.config_json).unwrap();
        config["config"]["Volumes"] = serde_json::json!({"/data":{}});
        assert!(parse_config(&serde_json::to_vec(&config).unwrap(), &fixture.platform, 1).is_err());
        assert!(
            parse_config(
                fixture.config_json.as_bytes(),
                &Platform::from_str("linux/arm64").unwrap(),
                1
            )
            .is_err()
        );
        assert!(parse_config(fixture.config_json.as_bytes(), &fixture.platform, 2).is_err());
        // A config variant must match a requested one (F50).
        let mut arm: serde_json::Value = serde_json::from_str(&fixture.config_json).unwrap();
        arm["architecture"] = "arm".into();
        arm["variant"] = "v6".into();
        let arm = serde_json::to_vec(&arm).unwrap();
        let v7 = Platform::from_str("linux/arm/v7").unwrap();
        assert!(parse_config(&arm, &v7, 1).is_err());
        parse_config(&arm, &Platform::from_str("linux/arm/v6").unwrap(), 1).unwrap();
        assert_eq!(fixture.config.entrypoint, ["/bin/sh", "-c"]);
        assert_eq!(fixture.config.user, "developer:developer");
    }

    /// The config fills in a missing variant and never replaces a requested
    /// one, so linux/arm/v7 never silently resolves to a v6 image (F50).
    #[test]
    fn a_requested_variant_is_kept_and_a_missing_one_filled_in() {
        let config = |variant: Option<&str>| {
            let mut config = serde_json::json!({
                "architecture":"arm", "os":"linux",
                "rootfs":{"type":"layers","diff_ids":[format!("sha256:{}", "1".repeat(64))]},
            });
            if let Some(variant) = variant {
                config["variant"] = variant.into();
            }
            serde_json::to_vec(&config).unwrap()
        };
        let v7 = Platform::from_str("linux/arm/v7").unwrap();
        let arm = Platform::from_str("linux/arm").unwrap();
        // No variant in the config: the requested one stays (same cache id).
        let selected = config_platform(v7.clone(), &config(None)).unwrap();
        assert_eq!(selected, v7);
        parse_config(&config(None), &selected, 1).unwrap();
        // Another variant in the config: kept, so parse_config refuses it.
        let selected = config_platform(v7.clone(), &config(Some("v6"))).unwrap();
        assert_eq!(selected, v7);
        assert!(parse_config(&config(Some("v6")), &selected, 1).is_err());
        // Nothing requested: the config's variant is taken.
        let selected = config_platform(arm.clone(), &config(Some("v6"))).unwrap();
        assert_eq!(selected, Platform::from_str("linux/arm/v6").unwrap());
        assert_eq!(config_platform(arm.clone(), &config(None)).unwrap(), arm);
        assert!(config_platform(arm, b"not json").is_err());
    }

    /// A failed export forgets every memo of that image ID, under any skopeo
    /// version, and nothing else (F51).
    #[test]
    fn a_failed_local_export_forgets_only_that_images_memos() {
        let dir = tempfile::tempdir().unwrap();
        let memos = dir.path();
        let id = format!("sha256:{}", "a".repeat(64));
        let other = format!("sha256:{}", "b".repeat(64));
        let names = [
            memo_name(&id, "skopeo version 1.20.0"),
            memo_name(&id, "skopeo version 1.21.0"),
            memo_name(&other, "skopeo version 1.20.0"),
            // Not a memo: another format version, or an unrelated file.
            format!("v1-{}.json", "a".repeat(64)),
            "notes.txt".into(),
        ];
        for name in &names {
            fs::write(memos.join(name), b"{}").unwrap();
        }
        forget_daemon_memos(memos, &id);
        let mut left: Vec<String> = fs::read_dir(memos)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut expected = names[2..].to_vec();
        expected.sort();
        assert_eq!(left, expected);
        // A missing directory is not an error.
        forget_daemon_memos(&memos.join("absent"), &id);
    }

    #[test]
    fn foreign_layers_and_blob_paths_cannot_escape_the_cache() {
        let mut blob = resolved_fixture().layers[0].clone();
        blob.urls.push("https://host.invalid/untrusted".into());
        assert!(validate_blob(&blob).is_err());
        blob.urls.clear();
        blob.digest = "sha256:../../escape".into();
        assert!(validate_blob(&blob).is_err());
        assert!(verify_bytes(b"corrupt", &resolved_fixture().layers[0]).is_err());
    }

    /// Writes a minimal OCI layout for `resolved` and returns the index JSON.
    fn write_layout(layout: &Path, resolved: &ResolvedImage) -> serde_json::Value {
        let blobs = layout.join("blobs/sha256");
        fs::create_dir_all(&blobs).unwrap();
        let put = |bytes: &[u8]| {
            let digest = sha256_digest(bytes);
            fs::write(blobs.join(digest.strip_prefix("sha256:").unwrap()), bytes).unwrap();
        };
        put(resolved.config_json.as_bytes());
        put(b"layer-bytes-are-not-a-real-tar");
        put(resolved.manifest_json.as_bytes());
        fs::write(
            layout.join("oci-layout"),
            br#"{"imageLayoutVersion":"1.0.0"}"#,
        )
        .unwrap();
        let index = serde_json::json!({"schemaVersion":2,"mediaType":OCI_INDEX,"manifests":[{
            "mediaType":OCI_MANIFEST,
            "digest":resolved.digest,
            "size":resolved.manifest_json.len(),
            "annotations":{"org.opencontainers.image.ref.name":"base"}
        }]});
        fs::write(layout.join("index.json"), index.to_string()).unwrap();
        index
    }

    #[test]
    fn corrupt_or_escaping_oci_layouts_fail_closed() {
        let resolved = resolved_fixture();
        let temporary = std::env::temp_dir().join(format!("bruh-layout-test-{}", Uuid::new_v4()));
        fs::create_dir(&temporary).unwrap();
        let fresh = |name: &str| {
            let layout = temporary.join(name);
            let index = write_layout(&layout, &resolved);
            (layout, index)
        };
        let blob_path = |layout: &Path, digest: &str| {
            layout
                .join("blobs/sha256")
                .join(digest.strip_prefix("sha256:").unwrap())
        };

        let (good, _) = fresh("good");
        assert_eq!(verify_layout(&good, &resolved).unwrap(), resolved.digest);

        // Corrupted layer, config and manifest bytes (same size, different hash).
        for (name, digest) in [
            ("layer", resolved.layers[0].digest.clone()),
            ("config", resolved.config_digest.clone()),
            ("manifest", resolved.digest.clone()),
        ] {
            let (layout, _) = fresh(name);
            let path = blob_path(&layout, &digest);
            let mut bytes = fs::read(&path).unwrap();
            bytes[0] ^= 1;
            fs::write(&path, bytes).unwrap();
            assert!(verify_layout(&layout, &resolved).is_err(), "{name}");
        }

        // Truncated and missing layer.
        let (layout, _) = fresh("truncated");
        let path = blob_path(&layout, &resolved.layers[0].digest);
        fs::write(&path, b"layer").unwrap();
        assert!(verify_layout(&layout, &resolved).is_err());
        fs::remove_file(&path).unwrap();
        assert!(verify_layout(&layout, &resolved).is_err());

        // A blob that is a symlink to a correct copy outside the layout.
        let (layout, _) = fresh("blob-symlink");
        let path = blob_path(&layout, &resolved.layers[0].digest);
        let outside = temporary.join("outside-layer");
        fs::rename(&path, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert!(verify_layout(&layout, &resolved).is_err());

        // blobs/sha256 itself redirected to a valid tree elsewhere.
        let (layout, _) = fresh("dir-symlink");
        let elsewhere = temporary.join("elsewhere");
        fs::rename(layout.join("blobs/sha256"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, layout.join("blobs/sha256")).unwrap();
        assert!(verify_layout(&layout, &resolved).is_err());
        let (layout, _) = fresh("blobs-symlink");
        fs::rename(layout.join("blobs"), temporary.join("blobs-elsewhere")).unwrap();
        std::os::unix::fs::symlink(temporary.join("blobs-elsewhere"), layout.join("blobs"))
            .unwrap();
        assert!(verify_layout(&layout, &resolved).is_err());

        // index.json / oci-layout symlinked, replaced by a FIFO, or oversized.
        let (layout, _) = fresh("index-symlink");
        fs::rename(layout.join("index.json"), temporary.join("index-elsewhere")).unwrap();
        std::os::unix::fs::symlink(temporary.join("index-elsewhere"), layout.join("index.json"))
            .unwrap();
        assert!(verify_layout(&layout, &resolved).is_err());
        let (layout, _) = fresh("index-fifo");
        fs::remove_file(layout.join("index.json")).unwrap();
        let fifo = CString::new(layout.join("index.json").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(verify_layout(&layout, &resolved).is_err());
        let (layout, _) = fresh("index-huge");
        fs::write(
            layout.join("index.json"),
            vec![b' '; MAX_JSON_BYTES as usize + 1],
        )
        .unwrap();
        assert!(verify_layout(&layout, &resolved).is_err());
        let (layout, _) = fresh("layout-version");
        fs::write(
            layout.join("oci-layout"),
            br#"{"imageLayoutVersion":"2.0.0"}"#,
        )
        .unwrap();
        assert!(verify_layout(&layout, &resolved).is_err());

        // Index variants: wrong tag, extra image, traversal digest, foreign URL,
        // non-OCI media type, size lie.
        type Mutation = (&'static str, fn(&mut serde_json::Value));
        let mutations: [Mutation; 6] = [
            ("tag", |index| {
                index["manifests"][0]["annotations"]["org.opencontainers.image.ref.name"] =
                    "other".into()
            }),
            ("extra", |index| {
                let extra = index["manifests"][0].clone();
                index["manifests"].as_array_mut().unwrap().push(extra)
            }),
            ("traversal", |index| {
                index["manifests"][0]["digest"] = "sha256:../../../etc/passwd".into()
            }),
            ("urls", |index| {
                index["manifests"][0]["urls"] = serde_json::json!(["https://host.invalid/m"])
            }),
            ("media-type", |index| {
                index["manifests"][0]["mediaType"] =
                    "application/vnd.docker.distribution.manifest.v2+json".into()
            }),
            ("size", |index| {
                index["manifests"][0]["size"] = (MAX_JSON_BYTES + 1).into()
            }),
        ];
        for (name, mutate) in mutations {
            let (layout, mut index) = fresh(&format!("index-{name}"));
            mutate(&mut index);
            fs::write(layout.join("index.json"), index.to_string()).unwrap();
            assert!(verify_layout(&layout, &resolved).is_err(), "{name}");
        }

        // A self-consistent layout whose layer differs from the frozen resolution.
        let mut other = resolved.clone();
        other.layers[0].digest = format!("sha256:{}", "3".repeat(64));
        assert!(verify_layout(&good, &other).is_err());

        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn cache_identity_ignores_mutable_tag_but_pins_platform_and_profile() {
        let mut resolved = resolved_fixture();
        let id = cache_id(&resolved);
        resolved.source_reference = "registry.example/dev:other-tag".into();
        assert_eq!(cache_id(&resolved), id);
        resolved.platform = Platform::from_str("linux/arm64").unwrap();
        assert_ne!(cache_id(&resolved), id);
    }

    #[test]
    fn sanitization_never_follows_guest_symlinks_and_rejects_external_hardlinks() {
        let temporary = std::env::temp_dir().join(format!("bruh-image-test-{}", Uuid::new_v4()));
        fs::create_dir(&temporary).unwrap();
        let rootfs = temporary.join("rootfs");
        fs::create_dir(&rootfs).unwrap();
        let outside = temporary.join("outside");
        fs::write(&outside, b"keep").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o6755)).unwrap();
        std::os::unix::fs::symlink(&outside, rootfs.join("guest-link")).unwrap();
        fs::write(rootfs.join("program"), b"not executed").unwrap();
        fs::set_permissions(rootfs.join("program"), fs::Permissions::from_mode(0o6755)).unwrap();
        fs::hard_link(rootfs.join("program"), rootfs.join("program-link")).unwrap();
        fs::create_dir(rootfs.join("mail")).unwrap();
        fs::set_permissions(rootfs.join("mail"), fs::Permissions::from_mode(0o2775)).unwrap();
        let mut special = sanitize_rootfs(&rootfs).unwrap();
        special.sort();
        assert_eq!(
            fs::metadata(rootfs.join("program")).unwrap().mode() & 0o6000,
            0
        );
        // What was stripped, by guest path, for runtimes with their own kernel;
        // a hardlinked file under whichever name came first (one inode).
        assert_eq!(special.len(), 2, "{special:?}");
        assert_eq!(special[0], ("/mail".to_owned(), 0o042775));
        assert!(special[1].0.starts_with("/program") && special[1].1 == 0o106755);
        assert_eq!(sanitize_rootfs(&rootfs).unwrap(), [], "idempotent");
        assert_eq!(fs::metadata(&outside).unwrap().mode() & 0o6000, 0o6000);
        fs::hard_link(&outside, rootfs.join("hardlink-escape")).unwrap();
        assert!(sanitize_rootfs(&rootfs).is_err());
        assert_eq!(fs::metadata(&outside).unwrap().mode() & 0o6000, 0o6000);
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    #[ignore = "needs root and BRUH_RUNSC_SCRATCH on a Btrfs pool"]
    fn privileged_unsealed_publication_is_sealed_not_accepted() {
        use crate::storage::privileged::{block_on, scratch};
        let Some(root) = scratch("images") else {
            return;
        };
        let resolved = resolved_fixture();
        block_on(async {
            let images = Images::new(root.clone()).unwrap();
            // The kernel behaviour that forces publish-then-seal: moving a read-only
            // subvolume to another directory must rewrite its `..` (EROFS).
            let probe = root.join("staging/probe");
            btrfs_create(&probe).await.unwrap();
            btrfs_set_readonly(&probe).await.unwrap();
            let error = publish_directory(&probe, &root.join("bases/probe-moved")).unwrap_err();
            assert!(error.to_string().contains("os error 30"), "{error}");
            crate::storage::btrfs_delete(&probe, None).await.unwrap();

            // A crash after publish_directory but before sealing.
            let id = cache_id(&resolved);
            let destination = root.join("bases").join(&id);
            let stage = root.join("staging/base-crashed");
            btrfs_create(&stage).await.unwrap();
            fs::set_permissions(&stage, fs::Permissions::from_mode(0o700)).unwrap();
            fs::create_dir_all(stage.join("bundle/rootfs/bin")).unwrap();
            let program = stage.join("bundle/rootfs/bin/program");
            fs::write(&program, b"x").unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o4755)).unwrap();
            let base = BaseImage {
                id: id.clone(),
                rootfs: destination.join("bundle/rootfs"),
                uuid: btrfs_uuid(&stage).unwrap(),
                materialization_profile: MATERIALIZATION_PROFILE.into(),
                oci_manifest_digest: resolved.digest.clone(),
                unpacker_version: "test".into(),
                resolved: resolved.clone(),
            };
            write_json_new(&stage.join("base.json"), &base).unwrap();
            publish_directory(&stage, &destination).unwrap();
            assert!(images.load_base(&id, Some(&resolved)).is_err());
            // No registry access: an existing destination is recovered in place.
            let loaded = images.materialize(&resolved).await.unwrap();
            assert_eq!(loaded.uuid, base.uuid);
            assert!(stamp_path(&destination).unwrap().readonly);
            assert_eq!(
                fs::metadata(destination.join("bundle/rootfs/bin/program"))
                    .unwrap()
                    .mode()
                    & 0o6000,
                0
            );
            assert_eq!(images.reopen(&loaded).await.unwrap(), loaded);

            // Digest-pinned resolution is served from the verified base: the
            // fixture registry does not exist, so any skopeo call would fail.
            let pinned = images
                .resolve(&resolved.pinned_reference, "linux/amd64")
                .await
                .unwrap();
            assert!(same_content(&pinned, &resolved));
            assert_eq!(pinned.pinned_reference, resolved.pinned_reference);
            // Another repository with the same digest is not served from cache.
            let other = resolved.pinned_reference.replace("/dev@", "/other@");
            let other = RegistryReference::parse(&other).unwrap();
            let amd64 = Platform::from_str("linux/amd64").unwrap();
            assert!(images.pinned_resolution(&other, &amd64).is_none());
            let tagged = RegistryReference::parse("registry.example/dev:mutable").unwrap();
            assert!(images.pinned_resolution(&tagged, &amd64).is_none());
            // A fresh service (empty memo) finds it on disk too.
            drop(images);
            let images = Images::new(root.clone()).unwrap();
            let start = std::time::Instant::now();
            let pinned = images
                .resolve(&resolved.pinned_reference, "linux/amd64")
                .await
                .unwrap();
            let cold_resolve = start.elapsed();
            assert!(same_content(&pinned, &resolved));
            let start = std::time::Instant::now();
            let first = images.materialize(&pinned).await.unwrap();
            let first_materialize = start.elapsed();
            let start = std::time::Instant::now();
            for _ in 0..100 {
                assert_eq!(images.materialize(&pinned).await.unwrap(), first);
            }
            let materialize = start.elapsed() / 100;
            let start = std::time::Instant::now();
            for _ in 0..100 {
                assert_eq!(images.reopen(&first).await.unwrap(), first);
            }
            let reopen = start.elapsed() / 100;
            eprintln!(
                "base: cold pinned resolve {cold_resolve:?}, materialize(cached) {first_materialize:?} then {materialize:?}, reopen {reopen:?}"
            );
            crate::storage::btrfs_delete(&destination, None)
                .await
                .unwrap();
        });
        fs::remove_dir(root.join("bases")).unwrap();
        fs::remove_dir(root.join("staging")).unwrap();
        fs::remove_file(root.join(".images.lock")).unwrap();
        fs::remove_dir(root).unwrap();
    }

    fn resolved_fixture_for(repo: &str, tag: &str, seed: u8) -> ResolvedImage {
        let diff_id = format!("sha256:{}", format!("{seed:02x}").repeat(32));
        let config_json = serde_json::json!({
            "architecture":"amd64", "os":"linux",
            "rootfs":{"type":"layers","diff_ids":[diff_id]},
            "config":{"Entrypoint":["/bin/sh","-c"],"Cmd":["echo ok"],"Env":["PATH=/usr/bin:/bin"],"WorkingDir":"/workspace","User":"developer:developer"}
        }).to_string();
        let layer_bytes = format!("layer-bytes-{seed}");
        let layer = ImageBlob {
            media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
            digest: sha256_digest(layer_bytes.as_bytes()),
            size: layer_bytes.len() as u64,
            urls: vec![],
        };
        let config_blob = ImageBlob {
            media_type: OCI_CONFIG.into(),
            digest: sha256_digest(config_json.as_bytes()),
            size: config_json.len() as u64,
            urls: vec![],
        };
        let manifest_json = serde_json::json!({"schemaVersion":2,"mediaType":OCI_MANIFEST,"config":config_blob,"layers":[layer]}).to_string();
        let platform = Platform::from_str("linux/amd64").unwrap();
        let (config, diff_ids) = parse_config(config_json.as_bytes(), &platform, 1).unwrap();
        let digest = sha256_digest(manifest_json.as_bytes());
        ResolvedImage {
            source_reference: format!("{repo}:{tag}"),
            pinned_reference: format!("{repo}@{digest}"),
            digest,
            platform,
            config_digest: config_blob.digest,
            layers: vec![layer],
            diff_ids,
            config,
            manifest_json,
            config_json,
        }
    }

    fn base_fixture(root: &Path, resolved: &ResolvedImage) -> BaseImage {
        let id = cache_id(resolved);
        BaseImage {
            id: id.clone(),
            rootfs: root.join("bases").join(&id).join("bundle/rootfs"),
            uuid: Uuid::new_v4().to_string(),
            materialization_profile: MATERIALIZATION_PROFILE.into(),
            oci_manifest_digest: sha256_digest(resolved.manifest_json.as_bytes()),
            unpacker_version: "umoci-test".into(),
            resolved: resolved.clone(),
        }
    }

    #[tokio::test]
    async fn image_operation_locks_do_not_serialize_unrelated_images_or_pinned_hits() {
        let dir = tempfile::tempdir().unwrap();
        let lock_file = File::create(dir.path().join(".images.lock")).unwrap();

        let resolved_a = resolved_fixture_for("registry.example/slow", "latest", 1);
        let resolved_b = resolved_fixture_for("registry.example/other", "latest", 2);
        let base_a = base_fixture(dir.path(), &resolved_a);
        let base_b = base_fixture(dir.path(), &resolved_b);
        let daemon_id_1 = format!("sha256:{}", "a".repeat(64));
        let daemon_id_2 = format!("sha256:{}", "b".repeat(64));
        let daemon_ref_1 = format!("{DAEMON}{daemon_id_1}");
        let daemon_ref_2 = format!("{DAEMON}{daemon_id_2}");
        let expected_pinned_a = ResolvedImage {
            source_reference: resolved_a.pinned_reference.clone(),
            ..resolved_a.clone()
        };

        let (slow_entered_tx, slow_entered_rx) = tokio::sync::oneshot::channel();
        let slow_entered_tx = Arc::new(std::sync::Mutex::new(Some(slow_entered_tx)));
        let (slow_release_tx, slow_release_rx) = tokio::sync::watch::channel(false);

        let (pin_entered_tx, pin_entered_rx) = tokio::sync::oneshot::channel();
        let pin_entered_tx = Arc::new(std::sync::Mutex::new(Some(pin_entered_tx)));
        let (pin_release_tx, pin_release_rx) = tokio::sync::watch::channel(false);
        let pinned_inspect_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let (daemon_entered_tx, daemon_entered_rx) = tokio::sync::oneshot::channel();
        let daemon_entered_tx = Arc::new(std::sync::Mutex::new(Some(daemon_entered_tx)));
        let (daemon_release_tx, daemon_release_rx) = tokio::sync::watch::channel(false);

        let (mat_entered_tx, mat_entered_rx) = tokio::sync::oneshot::channel();
        let mat_entered_tx = Arc::new(std::sync::Mutex::new(Some(mat_entered_tx)));
        let (mat_release_tx, mat_release_rx) = tokio::sync::watch::channel(false);
        let base_a_sealed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let base_a_built = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let images = Images {
            inner: Arc::new(Inner {
                root: dir.path().to_path_buf(),
                _lock: lock_file,
                operations: OperationLocks::default(),
                verified: std::sync::Mutex::new(HashMap::new()),
                pinned: std::sync::Mutex::new(HashMap::new()),
                hooks: Some(ImageHooks {
                    inspect: Some(Arc::new({
                        let resolved_a = resolved_a.clone();
                        let resolved_b = resolved_b.clone();
                        let slow_entered_tx = slow_entered_tx.clone();
                        let slow_release_rx = slow_release_rx.clone();
                        let pin_entered_tx = pin_entered_tx.clone();
                        let pin_release_rx = pin_release_rx.clone();
                        let pinned_inspect_calls = pinned_inspect_calls.clone();
                        move |reference, _, config| {
                            let reference = reference.to_owned();
                            let resolved_a = resolved_a.clone();
                            let resolved_b = resolved_b.clone();
                            let slow_entered_tx = slow_entered_tx.clone();
                            let mut slow_release_rx = slow_release_rx.clone();
                            let pin_entered_tx = pin_entered_tx.clone();
                            let mut pin_release_rx = pin_release_rx.clone();
                            let pinned_inspect_calls = pinned_inspect_calls.clone();
                            Box::pin(async move {
                                if reference == "registry.example/slow:latest" && !config {
                                    if let Some(tx) = slow_entered_tx.lock().unwrap().take() {
                                        let _ = tx.send(());
                                    }
                                    let _ = slow_release_rx.wait_for(|&r| r).await;
                                    return Ok(resolved_a.manifest_json.into_bytes());
                                }
                                if reference == resolved_a.pinned_reference {
                                    if config {
                                        return Ok(resolved_a.config_json.into_bytes());
                                    }
                                    pinned_inspect_calls
                                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    if let Some(tx) = pin_entered_tx.lock().unwrap().take() {
                                        let _ = tx.send(());
                                    }
                                    let _ = pin_release_rx.wait_for(|&r| r).await;
                                    return Ok(resolved_a.manifest_json.into_bytes());
                                }
                                if reference == "registry.example/other:latest" && !config {
                                    return Ok(resolved_b.manifest_json.into_bytes());
                                }
                                if reference == resolved_b.pinned_reference && config {
                                    return Ok(resolved_b.config_json.into_bytes());
                                }
                                anyhow::bail!("unexpected inspect reference {reference}")
                            })
                        }
                    })),
                    daemon_id: Some(Arc::new({
                        let daemon_id_1 = daemon_id_1.clone();
                        move |name| {
                            let name = name.to_owned();
                            let daemon_id_1 = daemon_id_1.clone();
                            Box::pin(async move {
                                anyhow::ensure!(
                                    name == "slow:latest",
                                    "unexpected daemon name lookup {name}"
                                );
                                Ok(daemon_id_1)
                            })
                        }
                    })),
                    convert_daemon: Some(Arc::new({
                        let daemon_ref_1 = daemon_ref_1.clone();
                        let daemon_ref_2 = daemon_ref_2.clone();
                        let resolved_a = resolved_a.clone();
                        let resolved_b = resolved_b.clone();
                        let daemon_entered_tx = daemon_entered_tx.clone();
                        let daemon_release_rx = daemon_release_rx.clone();
                        move |pinned, _| {
                            let pinned = pinned.to_owned();
                            let daemon_ref_1 = daemon_ref_1.clone();
                            let daemon_ref_2 = daemon_ref_2.clone();
                            let resolved_a = resolved_a.clone();
                            let resolved_b = resolved_b.clone();
                            let daemon_entered_tx = daemon_entered_tx.clone();
                            let mut daemon_release_rx = daemon_release_rx.clone();
                            Box::pin(async move {
                                if pinned == daemon_ref_1 {
                                    if let Some(tx) = daemon_entered_tx.lock().unwrap().take() {
                                        let _ = tx.send(());
                                    }
                                    let _ = daemon_release_rx.wait_for(|&r| r).await;
                                    return Ok((
                                        resolved_a.manifest_json.into_bytes(),
                                        resolved_a.config_json.into_bytes(),
                                    ));
                                }
                                if pinned == daemon_ref_2 {
                                    return Ok((
                                        resolved_b.manifest_json.into_bytes(),
                                        resolved_b.config_json.into_bytes(),
                                    ));
                                }
                                anyhow::bail!("unexpected daemon reference {pinned}")
                            })
                        }
                    })),
                    tool_version: Some(Arc::new(|program| {
                        let program = program.to_owned();
                        Box::pin(async move { Ok(format!("{program} test-version")) })
                    })),
                    load_base: Some(Arc::new({
                        let base_a = base_a.clone();
                        let base_b = base_b.clone();
                        let base_a_sealed = base_a_sealed.clone();
                        move |id, _| {
                            if id == base_a.id {
                                if base_a_sealed.load(std::sync::atomic::Ordering::SeqCst) {
                                    return Ok(base_a.clone());
                                }
                                anyhow::bail!("cold miss");
                            }
                            if id == base_b.id {
                                return Ok(base_b.clone());
                            }
                            anyhow::bail!("unexpected base id {id}")
                        }
                    })),
                    build_base: Some(Arc::new({
                        let base_a = base_a.clone();
                        let mat_entered_tx = mat_entered_tx.clone();
                        let mat_release_rx = mat_release_rx.clone();
                        let base_a_built = base_a_built.clone();
                        move |id, _| {
                            let id = id.to_owned();
                            let base_a = base_a.clone();
                            let mat_entered_tx = mat_entered_tx.clone();
                            let mut mat_release_rx = mat_release_rx.clone();
                            let base_a_built = base_a_built.clone();
                            Box::pin(async move {
                                anyhow::ensure!(id == base_a.id, "unexpected build id {id}");
                                anyhow::ensure!(
                                    !base_a_built.swap(true, std::sync::atomic::Ordering::SeqCst),
                                    "sealed base hit must not enter build"
                                );
                                if let Some(tx) = mat_entered_tx.lock().unwrap().take() {
                                    let _ = tx.send(());
                                }
                                let _ = mat_release_rx.wait_for(|&r| r).await;
                                Ok(base_a)
                            })
                        }
                    })),
                }),
            }),
        };

        // 1. Hold an in-flight resolve for slow:latest; unrelated registry,
        // daemon, materialize, and reopen calls complete without waiting, while
        // a second resolve for slow:latest serializes behind the first.
        let slow_task = tokio::spawn({
            let images = images.clone();
            async move {
                images
                    .resolve("registry.example/slow:latest", "linux/amd64")
                    .await
            }
        });
        slow_entered_rx.await.unwrap();

        let fast_other = tokio::time::timeout(
            Duration::from_secs(1),
            images.resolve("registry.example/other:latest", "linux/amd64"),
        )
        .await
        .expect("unrelated resolve must not wait on slow pull")
        .unwrap();
        assert_eq!(fast_other, resolved_b);

        let fast_daemon = tokio::time::timeout(
            Duration::from_secs(1),
            images.resolve(&daemon_ref_2, "linux/amd64"),
        )
        .await
        .expect("unrelated daemon resolve must not wait on slow pull")
        .unwrap();
        assert_eq!(fast_daemon.pinned_reference, daemon_ref_2);
        assert_eq!(fast_daemon.digest, resolved_b.digest);

        let fast_materialize =
            tokio::time::timeout(Duration::from_secs(1), images.materialize(&resolved_b))
                .await
                .expect("unrelated materialize must not wait on slow pull")
                .unwrap();
        assert_eq!(fast_materialize, base_b);

        let fast_reopen = tokio::time::timeout(Duration::from_secs(1), images.reopen(&base_b))
            .await
            .expect("unrelated reopen must not wait on slow pull")
            .unwrap();
        assert_eq!(fast_reopen, base_b);

        let same_resolve = tokio::spawn({
            let images = images.clone();
            async move {
                images
                    .resolve("registry.example/slow:latest", "linux/amd64")
                    .await
            }
        });
        tokio::task::yield_now().await;
        assert!(
            !same_resolve.is_finished(),
            "same-key resolve must wait on in-flight resolve"
        );
        let _ = slow_release_tx.send(true);
        assert_eq!(slow_task.await.unwrap().unwrap(), resolved_a);
        assert_eq!(same_resolve.await.unwrap().unwrap(), resolved_a);

        // 2. Pinned cache hit bypasses the resolve lock even when that exact
        // pinned key has an operation holding its lock.
        let pin_task = tokio::spawn({
            let images = images.clone();
            let reference = resolved_a.pinned_reference.clone();
            async move { images.resolve(&reference, "linux/amd64").await }
        });
        pin_entered_rx.await.unwrap();
        let pinned_source = RegistryReference::parse(&resolved_a.pinned_reference).unwrap();
        lock(&images.inner.pinned).insert(
            (pinned_source.normalized.clone(), "linux/amd64".into()),
            expected_pinned_a.clone(),
        );
        let pinned_hit = tokio::time::timeout(
            Duration::from_secs(1),
            images.resolve(&resolved_a.pinned_reference, "linux/amd64"),
        )
        .await
        .expect("pinned resolve hit must bypass in-flight lock")
        .unwrap();
        assert_eq!(pinned_hit, expected_pinned_a);
        assert_eq!(
            pinned_inspect_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "pinned hit must not call remote resolver"
        );
        let _ = pin_release_tx.send(true);
        assert_eq!(pin_task.await.unwrap().unwrap(), expected_pinned_a);

        // 3. Hold an in-flight daemon resolve for ID 1; ID 2 completes without
        // waiting while a tag resolving to ID 1 waits on the same daemon lock.
        let daemon_task = tokio::spawn({
            let images = images.clone();
            let daemon_ref_1 = daemon_ref_1.clone();
            async move { images.resolve(&daemon_ref_1, "linux/amd64").await }
        });
        daemon_entered_rx.await.unwrap();
        let fast_daemon_2 = tokio::time::timeout(
            Duration::from_secs(1),
            images.resolve(&daemon_ref_2, "linux/amd64"),
        )
        .await
        .expect("unrelated daemon image must not wait")
        .unwrap();
        assert_eq!(fast_daemon_2.pinned_reference, daemon_ref_2);

        let same_daemon = tokio::spawn({
            let images = images.clone();
            async move {
                images
                    .resolve("docker-daemon:slow:latest", "linux/amd64")
                    .await
            }
        });
        tokio::task::yield_now().await;
        assert!(
            !same_daemon.is_finished(),
            "same-key daemon resolve must wait on in-flight daemon resolve"
        );
        let _ = daemon_release_tx.send(true);
        let daemon_1 = daemon_task.await.unwrap().unwrap();
        assert_eq!(daemon_1.pinned_reference, daemon_ref_1);
        assert_eq!(daemon_1.digest, resolved_a.digest);
        let daemon_1_tag = same_daemon.await.unwrap().unwrap();
        assert_eq!(daemon_1_tag.source_reference, "docker-daemon:slow:latest");
        assert_eq!(daemon_1_tag.pinned_reference, daemon_ref_1);

        // 4. Hold an in-flight materialize for base A; an unrelated materialize,
        // an unrelated reopen, and a sealed-base fast-path hit for the SAME
        // base A all complete without waiting, while reopen for base A waits on
        // the base lock.
        let mat_task = tokio::spawn({
            let images = images.clone();
            let resolved_a = resolved_a.clone();
            async move { images.materialize(&resolved_a).await }
        });
        mat_entered_rx.await.unwrap();

        let fast_mat_b =
            tokio::time::timeout(Duration::from_secs(1), images.materialize(&resolved_b))
                .await
                .expect("unrelated materialize must not wait on base A")
                .unwrap();
        assert_eq!(fast_mat_b, base_b);

        let fast_reopen_b = tokio::time::timeout(Duration::from_secs(1), images.reopen(&base_b))
            .await
            .expect("unrelated reopen must not wait on base A")
            .unwrap();
        assert_eq!(fast_reopen_b, base_b);

        base_a_sealed.store(true, std::sync::atomic::Ordering::SeqCst);
        let sealed_hit_a =
            tokio::time::timeout(Duration::from_secs(1), images.materialize(&resolved_a))
                .await
                .expect("sealed base hit for same image must bypass base lock")
                .unwrap();
        assert_eq!(sealed_hit_a, base_a);

        let blocked_reopen_a = tokio::spawn({
            let images = images.clone();
            let base_a = base_a.clone();
            async move { images.reopen(&base_a).await }
        });
        tokio::task::yield_now().await;
        assert!(
            !blocked_reopen_a.is_finished(),
            "reopen for base A must serialize with in-flight materialize for base A"
        );
        let _ = mat_release_tx.send(true);
        assert_eq!(mat_task.await.unwrap().unwrap(), base_a);
        assert_eq!(blocked_reopen_a.await.unwrap().unwrap(), base_a);
    }
}
