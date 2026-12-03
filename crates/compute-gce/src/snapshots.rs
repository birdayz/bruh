//! Snapshots, instant first: a zonal in-place instant snapshot (seconds,
//! crash-consistent, the VM keeps running). Its standard copy, which alone
//! survives the source disk, is made before that disk is deleted, or right
//! after capture with `snapshot_promotion: eager`.
use crate::{
    Gce,
    api::{Method, filter, last_segment, status_of},
    config::resource_name,
    provider::{PROVIDER, SOURCE, hex},
};
use anyhow::{Context, Result, bail, ensure};
use bruh_compute::Snapshot;
use bruh_core::computer::{Computer, ExecRequest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::Instant;

/// `gce:<project>:<resource>:<numeric ID of the instant snapshot>` (or of the
/// standard snapshot when none was taken from an instant one).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SnapshotId {
    pub(crate) project: String,
    pub(crate) resource: String,
    pub(crate) numeric: String,
}

impl SnapshotId {
    pub(crate) fn parse(id: &str) -> Result<Self> {
        let invalid = || {
            anyhow::anyhow!(
                "snapshot must be an immutable gce:<project>:<resource>:<id> ID returned by snapshot/list_snapshots"
            )
        };
        let rest = id.strip_prefix("gce:").ok_or_else(invalid)?;
        let (rest, numeric) = rest.rsplit_once(':').ok_or_else(invalid)?;
        let (project, resource) = rest.rsplit_once(':').ok_or_else(invalid)?;
        ensure!(
            !project.is_empty()
                && resource_name(resource)
                && resource.starts_with("bruh-")
                && resource.contains("-s-")
                && (1..=20).contains(&numeric.len())
                && numeric.bytes().all(|b| b.is_ascii_digit()),
            invalid()
        );
        Ok(Self {
            project: project.into(),
            resource: resource.into(),
            numeric: numeric.into(),
        })
    }
    fn format(&self) -> String {
        format!("gce:{}:{}:{}", self.project, self.resource, self.numeric)
    }
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    ensure!(
        !bytes.is_empty()
            && bytes.len() <= 63
            && bytes[0].is_ascii_alphanumeric()
            && bytes[bytes.len() - 1].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'.'),
        "snapshot name must be 1–63 lowercase letters, digits, hyphens and dots, with a letter or digit at both ends"
    );
    Ok(())
}

pub(crate) struct CloneSource {
    pub(crate) field: &'static str,
    pub(crate) path: String,
    pub(crate) size_gb: u64,
    /// GCE requires a disk restored from an instant snapshot to keep the
    /// source disk's type; `None` lets the configured type apply.
    pub(crate) disk_type: Option<String>,
}

/// A resource path relative to the compute v1 root, from a full or partial URL.
fn relative(url: &str) -> &str {
    url.find("projects/").map_or(url, |at| &url[at..])
}

fn size_gb(raw: &Value) -> Result<u64> {
    raw["diskSizeGb"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .context("snapshot without a disk size")
}

/// The numeric identity a snapshot ID names: a standard snapshot promoted
/// from an instant one keeps the instant one's ID.
fn standard_numeric(raw: &Value) -> Option<&str> {
    raw["sourceInstantSnapshotId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or(raw["id"].as_str())
}

impl Gce {
    pub(crate) fn snapshot_resource(&self, name: &str) -> String {
        format!(
            "{}s-{}",
            self.prefix(),
            &hex(&Sha256::digest(name.as_bytes()))[..32]
        )
    }
    fn instant_path(&self, resource: &str) -> String {
        self.zone_path(&format!("instantSnapshots/{resource}"))
    }
    fn standard_path(&self, resource: &str) -> String {
        self.global_path(&format!("snapshots/{resource}"))
    }
    /// (name, source request) of an owned snapshot resource.
    fn describe(&self, raw: &Value) -> Result<(String, String)> {
        let refuse = || {
            anyhow::anyhow!(
                "refusing to manage GCE snapshot {} not owned by this provider",
                raw["name"].as_str().unwrap_or("?")
            )
        };
        if raw["labels"][PROVIDER].as_str() != Some(&self.hash()) {
            return Err(refuse());
        }
        let description: Value = raw["description"]
            .as_str()
            .and_then(|d| serde_json::from_str(d).ok())
            .ok_or_else(refuse)?;
        let (Some(name), Some(source)) = (
            description["name"].as_str(),
            description["source_request_id"].as_str(),
        ) else {
            return Err(refuse());
        };
        if raw["name"].as_str() != Some(&self.snapshot_resource(name))
            || raw["labels"][SOURCE].as_str() != Some(source)
        {
            return Err(refuse());
        }
        Ok((name.into(), source.into()))
    }
    fn info(&self, raw: &Value, instant: bool) -> Result<Snapshot> {
        let (name, source) = self.describe(raw)?;
        let created = raw["description"]
            .as_str()
            .and_then(|d| serde_json::from_str::<Value>(d).ok())
            .and_then(|d| d["created_at"].as_str().map(String::from));
        let numeric = if instant {
            raw["id"].as_str()
        } else {
            standard_numeric(raw)
        };
        Ok(Snapshot {
            id: SnapshotId {
                project: self.config.project.clone(),
                resource: self.snapshot_resource(&name),
                numeric: numeric.context("snapshot without an ID")?.into(),
            }
            .format(),
            name,
            source_request_id: source,
            created_at: created
                .unwrap_or_else(|| raw["creationTimestamp"].as_str().unwrap_or_default().into()),
        })
    }
    /// An ID naming one of this provider's snapshots, in this project.
    fn own_id(&self, id: &str) -> Result<SnapshotId> {
        let id = SnapshotId::parse(id)?;
        ensure!(
            id.project == self.config.project
                && id.resource.starts_with(&format!("{}s-", self.prefix())),
            "snapshot {} does not belong to this provider",
            id.format()
        );
        Ok(id)
    }
    /// The instant and standard resources an ID names; a resource of that
    /// name with another identity is an error, never silently substituted.
    async fn resolve(&self, id: &SnapshotId) -> Result<(Option<Value>, Option<Value>)> {
        let instant = self.get(&self.instant_path(&id.resource)).await?;
        let standard = self.get(&self.standard_path(&id.resource)).await?;
        if let Some(raw) = &instant {
            self.describe(raw)?;
            ensure!(
                raw["id"].as_str() == Some(&id.numeric),
                "snapshot ID mismatch: {} was recaptured",
                id.format()
            );
        }
        if let Some(raw) = &standard {
            self.describe(raw)?;
            ensure!(
                standard_numeric(raw) == Some(&id.numeric),
                "snapshot ID mismatch: {} was recaptured",
                id.format()
            );
        }
        Ok((instant, standard))
    }

    async fn await_status(&self, path: &str, kind: &str, deadline: Instant) -> Result<Value> {
        loop {
            let raw = self
                .get(path)
                .await?
                .with_context(|| format!("{kind} {} vanished", last_segment(path)))?;
            match raw["status"].as_str() {
                Some("READY") => return Ok(raw),
                Some("CREATING" | "UPLOADING") if Instant::now() < deadline => {
                    tokio::time::sleep(self.poll).await
                }
                Some("CREATING" | "UPLOADING") => bail!(
                    "timed out waiting for {kind} {} to become READY",
                    last_segment(path)
                ),
                status => bail!(
                    "{kind} {} is {}",
                    last_segment(path),
                    status.unwrap_or("unknown")
                ),
            }
        }
    }

    /// Starts the durable standard copy of an instant snapshot; does not wait.
    /// A replayed failure of the deterministic requestId is resubmitted fresh.
    async fn promote(&self, instant: &Value) -> Result<()> {
        let resource = instant["name"]
            .as_str()
            .context("instant snapshot without a name")?;
        let zone = instant["zone"]
            .as_str()
            .map(last_segment)
            .unwrap_or(&self.config.zone);
        let location = self
            .config
            .snapshot_storage_location
            .clone()
            .unwrap_or_else(|| self.config.region().into());
        let mut description: Value = instant["description"]
            .as_str()
            .and_then(|d| serde_json::from_str(d).ok())
            .context("instant snapshot without a description")?;
        description["created_at"] = instant["creationTimestamp"].clone();
        let body = json!({
            "name": resource,
            "sourceInstantSnapshot": format!("projects/{}/zones/{zone}/instantSnapshots/{resource}", self.config.project),
            "storageLocations": [location],
            "description": description.to_string(),
            "labels": instant["labels"],
        });
        let request_id = self.request_uuid(&[
            "standard",
            resource,
            instant["id"].as_str().unwrap_or_default(),
        ]);
        let path = self.global_path("snapshots");
        match self
            .submit(Method::Post, &path, &request_id, Some(body.clone()))
            .await
        {
            Err(error) if status_of(&error) == Some(409) => Ok(()),
            Ok(op) if op["status"] == "DONE" && crate::api::operation_error(&op).is_some() => {
                match self
                    .submit(
                        Method::Post,
                        &path,
                        &uuid::Uuid::new_v4().to_string(),
                        Some(body),
                    )
                    .await
                {
                    Err(error) if status_of(&error) == Some(409) => Ok(()),
                    other => other.map(drop).context("start the standard snapshot"),
                }
            }
            other => other.map(drop).context("start the standard snapshot"),
        }
    }

    async fn sync_guest(&self, request: &str) {
        if self.sync_timeout.is_zero() {
            return;
        }
        let sync = async {
            let guest = self.guest(request).await?;
            guest
                .exec(ExecRequest {
                    command: "sync".into(),
                    cwd: "/".into(),
                    timeout: Duration::from_secs(20),
                })
                .await
        };
        let _ = tokio::time::timeout(self.sync_timeout, sync).await;
    }

    pub(crate) async fn capture(&self, request: &str, name: &str) -> Result<Snapshot> {
        validate_name(name)?;
        let deadline = self.deadline();
        let resource = self.snapshot_resource(name);
        let instant_path = self.instant_path(&resource);
        let instant = self.get(&instant_path).await?;
        let standard = self.get(&self.standard_path(&resource)).await?;
        for raw in instant.iter().chain(&standard) {
            let (_, source) = self.describe(raw)?;
            ensure!(
                source == request,
                "snapshot name already belongs to a different source; choose a new name"
            );
        }
        if instant.is_some() {
            let instant = self
                .await_status(&instant_path, "instant snapshot", deadline)
                .await?;
            if standard.is_none() && self.eager() {
                self.promote(&instant).await?;
            }
            return self.info(&instant, true);
        }
        if let Some(standard) = standard {
            return self.info(&standard, false);
        }
        let source = self
            .raw_instance(request)
            .await?
            .context("snapshot source sandbox is missing")?;
        let disk = source["disks"]
            .as_array()
            .and_then(|disks| disks.iter().find(|d| d["boot"] == true))
            .and_then(|d| d["source"].as_str())
            .context("snapshot source has no boot disk")?
            .to_string();
        if source["status"] == "RUNNING" {
            self.sync_guest(request).await;
        }
        let body = json!({
            "name": resource,
            "sourceDisk": disk,
            "description": json!({"name": name, "source_request_id": request}).to_string(),
            "labels": {PROVIDER: self.hash(), SOURCE: request},
        });
        let request_id = self.request_uuid(&[
            request,
            "instant",
            name,
            source["id"].as_str().unwrap_or_default(),
        ]);
        self.insert(
            &self.zone_path("instantSnapshots"),
            &request_id,
            body,
            deadline,
        )
        .await
        .context("instant snapshot outcome may be uncertain; list snapshots before retrying")?;
        let instant = self
            .await_status(&instant_path, "instant snapshot", deadline)
            .await?;
        self.describe(&instant)?;
        if self.eager() {
            self.promote(&instant).await?;
        }
        self.info(&instant, true)
    }

    pub(crate) async fn snapshots(&self) -> Result<Vec<Snapshot>> {
        let owned = filter(&[(&format!("labels.{PROVIDER}"), &self.hash())]);
        let instants = self
            .list_all(&self.zone_path("instantSnapshots"), &owned)
            .await?;
        let standards = self
            .list_all(&self.global_path("snapshots"), &owned)
            .await?;
        let mut found = BTreeMap::new();
        for (raw, instant) in instants
            .iter()
            .map(|r| (r, true))
            .chain(standards.iter().map(|r| (r, false)))
        {
            if matches!(raw["status"].as_str(), Some("FAILED" | "DELETING")) {
                continue;
            }
            let Ok(snapshot) = self.info(raw, instant) else {
                continue;
            };
            found
                .entry(raw["name"].as_str().unwrap_or_default().to_string())
                .or_insert(snapshot);
        }
        let mut snapshots: Vec<Snapshot> = found.into_values().collect();
        snapshots.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        Ok(snapshots)
    }

    pub(crate) async fn clone_source(
        &self,
        snapshot: &str,
        deadline: Instant,
    ) -> Result<CloneSource> {
        let id = self.own_id(snapshot)?;
        let (instant, standard) = self.resolve(&id).await?;
        if let Some(instant) = instant.filter(|raw| raw["status"] == "READY") {
            let source = instant["sourceDisk"]
                .as_str()
                .context("instant snapshot without a source disk")?;
            let disk = self
                .get(relative(source))
                .await?
                .context("the instant snapshot's source disk is gone")?;
            let disk_type = disk["type"]
                .as_str()
                .map(last_segment)
                .context("source disk without a type")?;
            return Ok(CloneSource {
                field: "sourceInstantSnapshot",
                path: self.instant_path(&id.resource),
                size_gb: size_gb(&instant)?,
                disk_type: Some(disk_type.into()),
            });
        }
        if standard.is_none() {
            bail!(
                "snapshot {snapshot} has no READY instant snapshot in zone {} and no standard copy (one is made only before its source is deleted, or eagerly with snapshot_promotion: eager)",
                self.config.zone
            );
        }
        let path = self.standard_path(&id.resource);
        let standard = self.await_status(&path, "snapshot", deadline).await?;
        Ok(CloneSource {
            field: "sourceSnapshot",
            path,
            size_gb: size_gb(&standard)?,
            disk_type: None,
        })
    }

    pub(crate) async fn remove_snapshot(&self, snapshot: &str) -> Result<()> {
        let id = self.own_id(snapshot)?;
        let deadline = self.deadline();
        let (instant, standard) = self.resolve(&id).await?;
        let resource = &id.resource;
        if let Some(mut raw) = standard {
            let path = self.standard_path(resource);
            while matches!(raw["status"].as_str(), Some("CREATING" | "UPLOADING")) {
                ensure!(
                    Instant::now() < deadline,
                    "timed out waiting for snapshot {resource} to finish before deleting it"
                );
                tokio::time::sleep(self.poll).await;
                match self.get(&path).await? {
                    Some(next) => raw = next,
                    None => break,
                }
            }
            self.delete_resource(
                &path,
                &self.request_uuid(&["delete-standard", resource, &id.numeric]),
                deadline,
            )
            .await?;
        }
        if instant.is_some() {
            self.delete_resource(
                &self.instant_path(resource),
                &self.request_uuid(&["delete-instant", resource, &id.numeric]),
                deadline,
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn snapshot_residency(&self, snapshot: &str) -> Result<Option<Value>> {
        let id = self.own_id(snapshot)?;
        let (instant, standard) = self.resolve(&id).await?;
        let record = match (&instant, &standard) {
            (Some(raw), _) => self.info(raw, true)?,
            (None, Some(raw)) => self.info(raw, false)?,
            (None, None) => return Ok(None),
        };
        let local = instant.as_ref().is_some_and(|raw| raw["status"] == "READY");
        let remote = standard
            .as_ref()
            .is_some_and(|raw| raw["status"] == "READY");
        Ok(Some(json!({
            "snapshot": record,
            "residency": match (local, remote) {
                (true, true) => Some("local_remote"),
                (true, false) => Some("local"),
                (false, true) => Some("remote"),
                (false, false) => None,
            },
            "instant": instant.map(|raw| json!({
                "status": raw["status"],
                "scope": "zonal",
                "zone": raw["zone"].as_str().map(last_segment).unwrap_or(&self.config.zone),
                "dies_with_source_disk": true,
                "disk_size_gb": raw["diskSizeGb"],
            })),
            "standard": match standard {
                Some(raw) => json!({
                    "status": raw["status"],
                    "storage_locations": raw["storageLocations"],
                    "storage_bytes": raw["storageBytes"],
                }),
                None => json!({"status": "absent"}),
            },
            "promotion": self.config.snapshot_promotion,
            "revision": 1,
        })))
    }

    fn eager(&self) -> bool {
        self.config.snapshot_promotion == crate::SnapshotPromotion::Eager
    }

    /// Before a source disk goes, every instant snapshot of it must have a
    /// READY standard copy: an instant snapshot dies with its disk. Bounded
    /// separately from `timeout_secs`; on timeout nothing is deleted, and a
    /// retry continues the same standard snapshot.
    pub(crate) async fn promote_before_delete(&self, request: &str) -> Result<()> {
        let bound = Duration::from_secs(self.config.timeout_secs).max(self.promotion_timeout);
        let deadline = Instant::now() + bound;
        let mine = filter(&[
            (&format!("labels.{PROVIDER}"), &self.hash()),
            (&format!("labels.{SOURCE}"), request),
        ]);
        for instant in self
            .list_all(&self.zone_path("instantSnapshots"), &mine)
            .await?
        {
            let (_, source) = self.describe(&instant)?;
            ensure!(source == request, "instant snapshot source mismatch");
            let resource = instant["name"]
                .as_str()
                .context("instant snapshot without a name")?;
            let path = self.standard_path(resource);
            match self.get(&path).await? {
                Some(standard) if standard["status"] == "FAILED" => {
                    self.describe(&standard)?;
                    self.delete_resource(&path, &uuid::Uuid::new_v4().to_string(), deadline)
                        .await?;
                    self.promote(&instant).await?;
                }
                Some(standard) => {
                    self.describe(&standard)?;
                }
                None => {
                    ensure!(
                        instant["status"] == "READY",
                        "instant snapshot {resource} is {}; cannot preserve it before deleting its source",
                        instant["status"]
                    );
                    self.promote(&instant).await?;
                }
            }
            self.await_status(&path, "snapshot", deadline).await.with_context(|| {
                format!(
                    "refusing to delete the sandbox: standard snapshot {resource} is not durable after {} s; the VM and disk are untouched, retry delete to keep waiting for the same copy",
                    bound.as_secs()
                )
            })?;
            let numeric = instant["id"].as_str().unwrap_or_default();
            self.delete_resource(
                &self.instant_path(resource),
                &self.request_uuid(&["delete-instant", resource, numeric]),
                deadline,
            )
            .await?;
        }
        Ok(())
    }
}
