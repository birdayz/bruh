//! Host-owned catalog records and their API form. A record keeps the spec as
//! requested (zeros and empty strings mean "host default") next to the
//! effective resources and the resolved image, so a repeated reserve or
//! create can be compared with the original intent.

use crate::backend::RuntimeKind;
use crate::error::{Code, fault, refuse, require};
use crate::images::ResolvedImage;
use crate::runtime::RuntimeHandle;
use crate::storage::{Checkpoint, WorkingSet};
use anyhow::Result;
use bruh_sandbox_api::pb;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_PLATFORM: &str = "linux/amd64";
pub const MAX_LABELS: usize = 64;

/// The intent of a reservation, as requested.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub image: String,
    pub platform: String,
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub disk_bytes: u64,
    pub pids_limit: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub cpu_request_millis: u32,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub memory_request_bytes: u64,
    /// As requested: an ID or a name. The resolved ID is the record's origin.
    pub snapshot: String,
    /// The NetworkMode value; 0 means NETWORK_MODE_NONE. A cold start keeps
    /// it (with a new address for FULL); a clone takes its own from its
    /// request, nothing from the snapshot's source.
    pub network: i32,
    /// Run a Docker engine inside (SandboxSpec.docker.enabled).
    #[serde(default)]
    pub docker: bool,
    /// As requested; 0: disk-backed, nonzero: explicitly RAM-backed store.
    #[serde(default)]
    pub docker_storage_bytes: u64,
    /// As requested: the `pb::Runtime` value; 0 means the host's default.
    #[serde(default)]
    pub runtime: i32,
}

pub const FULL: i32 = pb::NetworkMode::NETWORK_MODE_FULL as i32;

/// Effective limits: the spec with the host's defaults filled in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub disk_bytes: u64,
    pub pids_limit: u32,
    #[serde(default)]
    pub cpu_request_millis: u32,
    #[serde(default)]
    pub memory_request_bytes: u64,
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}
fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

impl Resources {
    /// Records written before requests existed retain limit-as-request semantics.
    pub fn normalized(mut self) -> Self {
        if self.cpu_request_millis == 0 {
            self.cpu_request_millis = self.cpu_millis;
        }
        if self.memory_request_bytes == 0 {
            self.memory_request_bytes = self.memory_bytes;
        }
        self
    }

    pub fn validate(self) -> Result<()> {
        let value = self.normalized();
        require!(
            value.cpu_request_millis > 0 && value.cpu_request_millis <= value.cpu_millis,
            InvalidArgument,
            "cpu_request_millis must not exceed the effective CPU limit"
        );
        require!(
            value.memory_request_bytes > 0 && value.memory_request_bytes <= value.memory_bytes,
            InvalidArgument,
            "memory_request_bytes must not exceed the effective memory limit"
        );
        Ok(())
    }

    pub fn to_pb(self) -> pb::Resources {
        let value = self.normalized();
        pb::Resources {
            cpu_millis: value.cpu_millis,
            memory_bytes: value.memory_bytes,
            disk_bytes: value.disk_bytes,
            pids_limit: value.pids_limit,
            cpu_request_millis: value.cpu_request_millis,
            memory_request_bytes: value.memory_request_bytes,
            ..Default::default()
        }
    }
}

impl Spec {
    /// Validate a requested spec. Empty means "not given".
    pub fn from_pb(spec: Option<&pb::SandboxSpec>) -> Result<Self> {
        let Some(spec) = spec else {
            return Ok(Self::default());
        };
        let resources = spec.resources.as_option().cloned().unwrap_or_default();
        let value = Self {
            image: spec.image.clone(),
            platform: spec.platform.clone(),
            cpu_millis: resources.cpu_millis,
            memory_bytes: resources.memory_bytes,
            disk_bytes: resources.disk_bytes,
            pids_limit: resources.pids_limit,
            cpu_request_millis: resources.cpu_request_millis,
            memory_request_bytes: resources.memory_request_bytes,
            snapshot: spec.snapshot.clone(),
            network: spec.network.to_i32(),
            docker: spec.docker.as_option().is_some_and(|d| d.enabled),
            docker_storage_bytes: spec.docker.as_option().map_or(0, |d| d.storage_bytes),
            runtime: spec.runtime.to_i32(),
        };
        value.validate()?;
        Ok(value)
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<()> {
        if !self.image.is_empty() {
            validate_image(&self.image)?;
        }
        require!(
            RuntimeKind::from_pb(self.runtime).is_ok(),
            InvalidArgument,
            "unknown runtime {}: use RUNTIME_GVISOR or RUNTIME_FIRECRACKER",
            self.runtime
        );
        require!(
            !self.docker || self.network == FULL,
            InvalidArgument,
            "docker.enabled requires NETWORK_MODE_FULL"
        );
        require!(
            self.docker || self.docker_storage_bytes == 0,
            InvalidArgument,
            "docker.storage_bytes needs docker.enabled"
        );
        require!(
            self.docker_storage_bytes == 0 || self.docker_storage_bytes >= 64 << 20,
            InvalidArgument,
            "docker.storage_bytes must be at least 64 MiB"
        );
        require!(
            self.platform.is_empty() || self.platform == DEFAULT_PLATFORM,
            InvalidArgument,
            "platform {:?} is not supported; this host runs linux/amd64",
            self.platform
        );
        require!(
            self.cpu_millis <= 1_000_000,
            InvalidArgument,
            "cpu_millis must be at most 1000000"
        );
        require!(
            self.memory_bytes == 0
                || (128 * 1024 * 1024..=i64::MAX as u64).contains(&self.memory_bytes),
            InvalidArgument,
            "memory_bytes must be at least 128 MiB"
        );
        require!(
            self.disk_bytes == 0
                || ((1 << 30..=i64::MAX as u64).contains(&self.disk_bytes)
                    && self.disk_bytes.is_multiple_of(4096)),
            InvalidArgument,
            "disk_bytes must be at least 1 GiB, 4 KiB aligned, and fit a signed 64-bit count"
        );
        require!(
            self.cpu_request_millis <= 1_000_000
                && (self.cpu_millis == 0 || self.cpu_request_millis <= self.cpu_millis),
            InvalidArgument,
            "cpu_request_millis must not exceed the CPU limit"
        );
        require!(
            self.memory_request_bytes <= i64::MAX as u64
                && (self.memory_bytes == 0 || self.memory_request_bytes <= self.memory_bytes),
            InvalidArgument,
            "memory_request_bytes must not exceed the memory limit"
        );
        require!(
            self.pids_limit <= 1_000_000,
            InvalidArgument,
            "pids_limit must be at most 1000000"
        );
        match <pb::NetworkMode as buffa::Enumeration>::from_i32(self.network) {
            Some(
                pb::NetworkMode::NETWORK_MODE_UNSPECIFIED
                | pb::NetworkMode::NETWORK_MODE_NONE
                | pb::NetworkMode::NETWORK_MODE_FULL,
            ) => {}
            _ => refuse!(
                Unimplemented,
                "network mode {} is not supported",
                self.network
            ),
        }
        Ok(())
    }

    pub fn resources(&self, defaults: Resources) -> Resources {
        let or = |value: u64, default: u64| if value == 0 { default } else { value };
        Resources {
            cpu_millis: or(self.cpu_millis.into(), defaults.cpu_millis.into()) as u32,
            memory_bytes: or(self.memory_bytes, defaults.memory_bytes),
            disk_bytes: or(self.disk_bytes, defaults.disk_bytes),
            pids_limit: or(self.pids_limit.into(), defaults.pids_limit.into()) as u32,
            cpu_request_millis: or(
                self.cpu_request_millis.into(),
                defaults.cpu_request_millis.into(),
            ) as u32,
            memory_request_bytes: or(self.memory_request_bytes, defaults.memory_request_bytes),
        }
        .normalized()
    }

    pub fn to_pb(&self) -> pb::SandboxSpec {
        pb::SandboxSpec {
            image: self.image.clone(),
            platform: self.platform.clone(),
            resources: buffa::MessageField::some(pb::Resources {
                cpu_millis: self.cpu_millis,
                memory_bytes: self.memory_bytes,
                disk_bytes: self.disk_bytes,
                pids_limit: self.pids_limit,
                cpu_request_millis: self.cpu_request_millis,
                memory_request_bytes: self.memory_request_bytes,
                ..Default::default()
            }),
            snapshot: self.snapshot.clone(),
            network: self.network.into(),
            docker: if self.docker || self.docker_storage_bytes > 0 {
                buffa::MessageField::some(pb::DockerEngine {
                    enabled: self.docker,
                    storage_bytes: self.docker_storage_bytes,
                    ..Default::default()
                })
            } else {
                buffa::MessageField::none()
            },
            runtime: self.runtime.into(),
            ..Default::default()
        }
    }

    /// The runtime this spec runs under on a host defaulting to `default`.
    pub fn runtime_kind(&self, default: RuntimeKind) -> RuntimeKind {
        RuntimeKind::from_pb(self.runtime)
            .ok()
            .flatten()
            .unwrap_or(default)
    }

    /// The Docker store mode when enabled: zero keeps it on disk, nonzero
    /// requests a tmpfs bounded by the sandbox's memory at admission.
    pub fn docker_storage(&self) -> Option<u64> {
        self.docker.then_some(self.docker_storage_bytes)
    }
}

fn validate_image(image: &str) -> Result<()> {
    require!(
        image.len() <= 1024
            && !image.starts_with('-')
            && !image.chars().any(|c| c.is_whitespace() || c.is_control()),
        InvalidArgument,
        "invalid image reference {image:?}"
    );
    Ok(())
}

/// Sandbox names: lowercase letters, digits and '-', starting
/// with a letter, at most 63 characters, and not UUID-shaped (a name must
/// never be mistaken for an ID).
pub fn validate_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    require!(
        !bytes.is_empty()
            && bytes.len() <= 63
            && bytes[0].is_ascii_lowercase()
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-'),
        InvalidArgument,
        "invalid name {name:?}: use lowercase letters, digits and '-', starting with a letter, at most 63 characters"
    );
    require!(
        uuid::Uuid::parse_str(name).is_err(),
        InvalidArgument,
        "name {name:?} looks like a UUID"
    );
    Ok(())
}

/// Snapshot names are metadata, not hostnames or paths. Allow dots and a
/// leading digit, but require alphanumeric ends and keep names distinct from IDs.
pub fn validate_snapshot_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    let alphanumeric = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    require!(
        !bytes.is_empty()
            && bytes.len() <= 63
            && alphanumeric(&bytes[0])
            && alphanumeric(&bytes[bytes.len() - 1])
            && bytes
                .iter()
                .all(|b| alphanumeric(b) || *b == b'-' || *b == b'.'),
        InvalidArgument,
        "invalid snapshot name {name:?}: use lowercase letters, digits, '-' and '.', starting and ending with a letter or digit, at most 63 characters"
    );
    require!(
        uuid::Uuid::parse_str(name).is_err(),
        InvalidArgument,
        "snapshot name {name:?} looks like a UUID"
    );
    Ok(())
}

pub fn validate_labels(labels: &BTreeMap<String, String>) -> Result<()> {
    require!(
        labels.len() <= MAX_LABELS,
        InvalidArgument,
        "at most {MAX_LABELS} labels"
    );
    for (key, value) in labels {
        require!(
            !key.is_empty()
                && key.len() <= 128
                && !key
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == '='),
            InvalidArgument,
            "invalid label key {key:?}"
        );
        require!(
            value.len() <= 1024 && !value.chars().any(char::is_control),
            InvalidArgument,
            "invalid value for label {key:?}"
        );
    }
    Ok(())
}

/// A canonical lowercase UUID, or `invalid_argument`.
pub fn validate_id(id: &str) -> Result<()> {
    let canonical = uuid::Uuid::parse_str(id)
        .map(|parsed| parsed.hyphenated().to_string() == id)
        .unwrap_or(false);
    require!(
        canonical,
        InvalidArgument,
        "expected a canonical lowercase UUID, got {id:?}"
    );
    Ok(())
}

/// How a request field names a sandbox or snapshot.
#[derive(Debug, PartialEq, Eq)]
pub enum Reference<'a> {
    Id(&'a str),
    Name(&'a str),
}

/// A sandbox reference retains the hostname-safe sandbox name rules.
pub fn reference(value: &str) -> Result<Reference<'_>> {
    reference_with(value, validate_name)
}

/// A snapshot reference permits dotted names without relaxing sandbox lookup.
pub fn snapshot_reference(value: &str) -> Result<Reference<'_>> {
    reference_with(value, validate_snapshot_name)
}

fn reference_with(value: &str, validate: fn(&str) -> Result<()>) -> Result<Reference<'_>> {
    require!(
        !value.is_empty(),
        InvalidArgument,
        "a sandbox or snapshot ID or name is required"
    );
    if uuid::Uuid::parse_str(value).is_ok() {
        validate_id(value)?;
        return Ok(Reference::Id(value));
    }
    validate(value)?;
    Ok(Reference::Name(value))
}

/// Durable execution target. Unspecified exists only to identify legacy records;
/// startup migrates it before a controller is admitted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredExecution {
    #[default]
    Unspecified,
    Reserved,
    Running,
    Paused,
    Suspended,
    Deleted,
}

/// Launch provenance survives diagnostic phases and pre-writer preparation.
/// `Current` never authorizes fallback from possibly used writable files.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaunchSource {
    #[default]
    Unspecified,
    Image,
    Checkpoint {
        generation: String,
    },
    Current,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxRecord {
    pub id: String,
    pub name: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub spec: Spec,
    pub resources: Resources,
    /// The effective runtime, fixed at reservation: every launch, pause and
    /// teardown of this sandbox goes to it.
    #[serde(default)]
    pub runtime_kind: RuntimeKind,
    pub image: ResolvedImage,
    pub state: String,
    /// Command-acceptance CAS epoch, independent of status and desired generation.
    pub revision: u64,
    #[serde(default)]
    pub desired_execution: DesiredExecution,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub observed_generation: u64,
    #[serde(default)]
    pub status_version: u64,
    #[serde(default)]
    pub suspend_memory: bool,
    #[serde(default)]
    pub controller_error: Option<String>,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub ready_reason: String,
    #[serde(default)]
    pub observed_at: String,
    #[serde(default)]
    pub ready_transition_time: String,
    /// Exact host-owned guest Hold token, distinct from admission fencing.
    #[serde(default)]
    pub guest_hold_token: Option<String>,
    /// Set durably before attempting the first runtime launch. Once a writer
    /// may have run, losing its current files never authorizes origin rollback.
    #[serde(default)]
    pub execution_started: bool,
    #[serde(default)]
    pub launch_source: LaunchSource,
    /// Advanced before lifecycle reopening: launch/restore, resume, owned Hold release.
    #[serde(default)]
    pub write_epoch: u64,
    /// The resolved source snapshot ID.
    pub origin: Option<String>,
    pub working: Option<WorkingSet>,
    /// Proof that `working` exactly matches the selected sealed checkpoint:
    /// either the stopped source or an untouched prepared clone. Cleared
    /// durably before a launch can write to it.
    pub prepared_generation: Option<String>,
    pub planned_working: Option<String>,
    pub runtime: Option<RuntimeHandle>,
    pub planned_runtime: Option<String>,
    pub checkpoint: Option<String>,
    pub planned_checkpoint: Option<String>,
    #[serde(default)]
    pub planned_checkpoint_revision: Option<u64>,
    #[serde(default)]
    pub planned_checkpoint_epoch: Option<u64>,
    #[serde(default)]
    pub planned_checkpoint_working: Option<String>,
    pub fence: Option<String>,
    pub pending_operation: Option<String>,
    pub error: Option<String>,
    pub create_time: String,
    pub update_time: String,
}

impl SandboxRecord {
    pub fn live(&self) -> bool {
        self.state != "deleted"
    }

    /// Whether proxied guest calls are admitted.
    pub fn admits(&self) -> bool {
        self.desired_execution == DesiredExecution::Running
            && self.state == "running"
            && self.fence.is_none()
            && self.runtime.is_some()
            && self.ready
            && self.observed_generation == self.generation
    }

    pub fn to_pb(&self, host_id: &str) -> pb::Sandbox {
        let running = matches!(self.state.as_str(), "running" | "paused");
        let selected = self
            .checkpoint
            .as_ref()
            .filter(|_| matches!(self.state.as_str(), "suspended" | "recovery_required"));
        let mut spec = self.spec.to_pb();
        spec.execution = match self.desired_execution {
            DesiredExecution::Unspecified => pb::SandboxExecution::SANDBOX_EXECUTION_UNSPECIFIED,
            DesiredExecution::Reserved => pb::SandboxExecution::SANDBOX_EXECUTION_RESERVED,
            DesiredExecution::Running => pb::SandboxExecution::SANDBOX_EXECUTION_RUNNING,
            DesiredExecution::Paused => pb::SandboxExecution::SANDBOX_EXECUTION_PAUSED,
            DesiredExecution::Suspended => pb::SandboxExecution::SANDBOX_EXECUTION_SUSPENDED,
            DesiredExecution::Deleted => pb::SandboxExecution::SANDBOX_EXECUTION_DELETED,
        }
        .into();
        let incarnation = self
            .runtime
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_default();
        pb::Sandbox {
            id: self.id.clone(),
            name: self.name.clone().unwrap_or_default(),
            labels: self
                .labels
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            spec: buffa::MessageField::some(spec),
            image: buffa::MessageField::some(image_pb(&self.image)),
            state: sandbox_state(&self.state).into(),
            revision: self.revision,
            generation: self.generation,
            status: buffa::MessageField::some(pb::SandboxStatus {
                observed_generation: self.observed_generation,
                status_version: self.status_version,
                phase: sandbox_state(&self.state).into(),
                observed_at: self.observed_at.clone(),
                incarnation_id: incarnation.clone(),
                conditions: vec![pb::SandboxCondition {
                    r#type: "Ready".into(),
                    status: if self.admits() && !self.observed_at.is_empty() {
                        pb::ConditionStatus::CONDITION_STATUS_TRUE
                    } else if matches!(self.state.as_str(), "unknown" | "recovery_required") {
                        pb::ConditionStatus::CONDITION_STATUS_UNKNOWN
                    } else {
                        pb::ConditionStatus::CONDITION_STATUS_FALSE
                    }
                    .into(),
                    reason: self.ready_reason.clone(),
                    message: crate::error::redact(
                        self.controller_error.as_deref().unwrap_or_default(),
                    ),
                    observed_generation: self.observed_generation,
                    incarnation_id: incarnation,
                    last_transition_time: self.ready_transition_time.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            // host.proto: "the selected checkpoint while suspended". A record
            // keeps its last checkpoint after a start (a cold start clones
            // it), but a running sandbox does not run from it.
            checkpoint_id: selected.cloned().unwrap_or_default(),
            checkpoint_residency: if selected.is_some() {
                pb::Residency::RESIDENCY_LOCAL
            } else {
                pb::Residency::RESIDENCY_UNSPECIFIED
            }
            .into(),
            incarnation_id: if running {
                self.runtime
                    .as_ref()
                    .map(|r| r.id.clone())
                    .unwrap_or_default()
            } else {
                String::new()
            },
            operation_id: self.pending_operation.clone().unwrap_or_default(),
            error: crate::error::redact(self.error.as_deref().unwrap_or_default()),
            host_id: host_id.into(),
            create_time: self.create_time.clone(),
            update_time: self.update_time.clone(),
            runtime: self.runtime_kind.to_pb().into(),
            effective_resources: buffa::MessageField::some(self.resources.to_pb()),
            ..Default::default()
        }
    }
}

pub fn sandbox_state(state: &str) -> pb::SandboxState {
    use pb::SandboxState::*;
    match state {
        "reserved" => SANDBOX_STATE_RESERVED,
        "creating" => SANDBOX_STATE_CREATING,
        "running" => SANDBOX_STATE_RUNNING,
        "paused" => SANDBOX_STATE_PAUSED,
        "suspended" => SANDBOX_STATE_SUSPENDED,
        "recovery_required" => SANDBOX_STATE_RECOVERY_REQUIRED,
        "deleting" => SANDBOX_STATE_DELETING,
        "deleted" => SANDBOX_STATE_DELETED,
        "unknown" => SANDBOX_STATE_UNKNOWN,
        "unsatisfied" => SANDBOX_STATE_UNSATISFIED,
        _ => SANDBOX_STATE_UNSPECIFIED,
    }
}

pub fn image_pb(image: &ResolvedImage) -> pb::ResolvedImage {
    pb::ResolvedImage {
        reference: image.pinned_reference.clone(),
        digest: image.digest.clone(),
        platform: image.platform.to_string(),
        environment: image.config.env.clone(),
        working_directory: image.config.working_dir.clone(),
        user: image.config.user.clone(),
        ..Default::default()
    }
}

/// A sealed checkpoint. Named snapshots and suspended sandboxes reference
/// generations; one is deleted when nothing references it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generation {
    pub id: String,
    pub source: String,
    pub image: ResolvedImage,
    pub payload: Checkpoint,
    pub create_time: String,
    pub consistency: String,
    /// The runtime of the sandbox it was taken from: a Firecracker
    /// generation holds its root filesystem as a disk image.
    #[serde(default)]
    pub runtime: RuntimeKind,
    /// Firecracker root disk capacity; zero on legacy generations until read
    /// from the checkpoint's actual disk metadata.
    #[serde(default)]
    pub disk_bytes: u64,
    /// Set when it also holds the guest's memory (`SUSPEND_MODE_MEMORY`):
    /// it then starts warm, and only as its source ran.
    #[serde(default)]
    pub memory: Option<SavedMemory>,
}

/// What a memory generation's guest needs to resume as it was saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedMemory {
    /// The guest is held with it (the suspension drained it): released once
    /// restored.
    pub hold_token: String,
    /// The VM's size is part of its state.
    pub resources: Resources,
    /// The network mode: a guest with a NIC needs one.
    pub network: i32,
    pub docker: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedSnapshot {
    pub id: String,
    pub name: String,
    pub source: String,
    pub generation: String,
    pub image: ResolvedImage,
    pub create_time: String,
    pub deleted: bool,
    /// Its generation's runtime.
    #[serde(default)]
    pub runtime: RuntimeKind,
    /// Its generation holds memory: clones resume warm.
    #[serde(default)]
    pub memory: bool,
}

impl NamedSnapshot {
    /// `referenced_by` lists sandbox IDs (pin owners are `sandbox:<id>`).
    pub fn to_pb(&self, references: Vec<String>) -> pb::Snapshot {
        pb::Snapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            source_sandbox_id: self.source.clone(),
            generation_id: self.generation.clone(),
            residency: pb::Residency::RESIDENCY_LOCAL.into(),
            image: buffa::MessageField::some(image_pb(&self.image)),
            referenced_by: references
                .into_iter()
                .map(|owner| {
                    owner
                        .strip_prefix("sandbox:")
                        .map(str::to_owned)
                        .unwrap_or(owner)
                })
                .collect(),
            create_time: self.create_time.clone(),
            runtime: self.runtime.to_pb().into(),
            mode: match self.memory {
                true => pb::SuspendMode::SUSPEND_MODE_MEMORY,
                false => pb::SuspendMode::SUSPEND_MODE_FILESYSTEM,
            }
            .into(),
            ..Default::default()
        }
    }
}

/// The current time as RFC 3339 UTC with millisecond precision.
pub fn now() -> String {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    rfc3339(elapsed.as_secs() as i64, elapsed.subsec_millis())
}

/// Civil date from days since the epoch (Howard Hinnant's algorithm).
pub fn rfc3339(seconds: i64, millis: u32) -> String {
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        time / 3600,
        time % 3600 / 60,
        time % 60
    )
}

/// Whether a create's optional fields agree with a reservation: each is
/// either empty or equal.
pub fn matches_reservation(
    record: &SandboxRecord,
    name: &str,
    labels: &BTreeMap<String, String>,
    spec: &Spec,
) -> Result<()> {
    let fits = (name.is_empty() || record.name.as_deref() == Some(name))
        && (labels.is_empty() || *labels == record.labels)
        && (spec.is_empty() || *spec == record.spec);
    if !fits {
        return Err(fault(
            Code::AlreadyExists,
            format!(
                "sandbox {} was reserved with a different name, labels or spec",
                record.id
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::code_of;

    #[test]
    fn names_follow_the_pattern_and_are_never_uuid_shaped() {
        for name in ["a", "dev-box", "x1", &format!("a{}", "b".repeat(62))] {
            validate_name(name).unwrap();
        }
        for name in [
            "",
            "1abc",
            "-a",
            "Upper",
            "a_b",
            "a.b",
            "a/b",
            "a b",
            &"a".repeat(64),
            // Lowercase hex in UUID shape matches the character pattern.
            "abcdefab-abcd-4bcd-8bcd-abcdefabcdef",
        ] {
            let error = validate_name(name).unwrap_err();
            assert_eq!(code_of(&error), Code::InvalidArgument, "{name:?}");
        }
    }

    #[test]
    fn references_are_ids_or_names() {
        let id = "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a";
        assert_eq!(reference(id).unwrap(), Reference::Id(id));
        assert_eq!(reference("dev").unwrap(), Reference::Name("dev"));
        for bad in [
            "",
            &id.to_uppercase(),
            &id.replace('-', ""),
            "a.b",
            "1abc",
            "../x",
            "/var/lib",
        ] {
            assert_eq!(code_of(&reference(bad).unwrap_err()), Code::InvalidArgument);
        }
    }

    #[test]
    fn snapshot_names_allow_safe_dots_but_not_paths_or_uuid_shapes() {
        for name in ["a", "1", "v1.2", "1.2.3", "base.1-rc2", &"a".repeat(63)] {
            validate_snapshot_name(name).unwrap();
        }
        for name in [
            "",
            ".",
            "..",
            ".base",
            "base.",
            "-base",
            "base-",
            "Upper",
            "a_b",
            "a/b",
            "a\\b",
            "../x",
            "x/../y",
            "a b",
            "a\nb",
            "a\0b",
            "é",
            &"a".repeat(64),
            "abcdefab-abcd-4bcd-8bcd-abcdefabcdef",
        ] {
            let error = validate_snapshot_name(name).unwrap_err();
            assert_eq!(code_of(&error), Code::InvalidArgument, "{name:?}");
        }
    }

    #[test]
    fn snapshot_references_allow_dotted_names_and_keep_canonical_ids() {
        let id = "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a";
        assert_eq!(snapshot_reference(id).unwrap(), Reference::Id(id));
        assert_eq!(
            snapshot_reference("base.1").unwrap(),
            Reference::Name("base.1")
        );
        for bad in [
            "",
            &id.to_uppercase(),
            &id.replace('-', ""),
            ".",
            "..",
            "../x",
            "/var/lib",
        ] {
            assert_eq!(
                code_of(&snapshot_reference(bad).unwrap_err()),
                Code::InvalidArgument,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn specs_validate_and_fill_host_defaults() {
        let defaults = Resources {
            cpu_millis: 1000,
            memory_bytes: 2 << 30,
            disk_bytes: 0,
            pids_limit: 4096,
            cpu_request_millis: 0,
            memory_request_bytes: 0,
        };
        let spec = Spec::from_pb(Some(&pb::SandboxSpec {
            image: "ubuntu:24.04".into(),
            resources: buffa::MessageField::some(pb::Resources {
                cpu_millis: 2500,
                ..Default::default()
            }),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(
            spec.resources(defaults),
            Resources {
                cpu_millis: 2500,
                cpu_request_millis: 2500,
                memory_request_bytes: defaults.memory_bytes,
                ..defaults
            }
        );
        assert!(Spec::from_pb(None).unwrap().is_empty());
        let reject = |spec: pb::SandboxSpec| code_of(&Spec::from_pb(Some(&spec)).unwrap_err());
        assert_eq!(
            reject(pb::SandboxSpec {
                image: "--danger".into(),
                ..Default::default()
            }),
            Code::InvalidArgument
        );
        assert_eq!(
            reject(pb::SandboxSpec {
                platform: "linux/arm64".into(),
                ..Default::default()
            }),
            Code::InvalidArgument
        );
        assert_eq!(
            reject(pb::SandboxSpec {
                resources: buffa::MessageField::some(pb::Resources {
                    memory_bytes: 1 << 20,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            Code::InvalidArgument
        );
        assert_eq!(
            reject(pb::SandboxSpec {
                network: 7.into(),
                ..Default::default()
            }),
            Code::Unimplemented
        );
        let round = Spec::from_pb(Some(&spec.to_pb())).unwrap();
        assert_eq!(round, spec);
    }

    #[test]
    fn docker_needs_full_networking_and_defaults_to_disk() {
        let docker = |network: pb::NetworkMode, storage: u64| pb::SandboxSpec {
            image: "docker-daemon:bruh-sandbox-dind:dev".into(),
            network: network.into(),
            docker: buffa::MessageField::some(pb::DockerEngine {
                enabled: true,
                storage_bytes: storage,
                ..Default::default()
            }),
            ..Default::default()
        };
        let error =
            Spec::from_pb(Some(&docker(pb::NetworkMode::NETWORK_MODE_NONE, 0))).unwrap_err();
        assert_eq!(code_of(&error), Code::InvalidArgument);
        let spec = Spec::from_pb(Some(&docker(pb::NetworkMode::NETWORK_MODE_FULL, 0))).unwrap();
        assert_eq!(spec.docker_storage(), Some(0));
        assert_eq!(Spec::from_pb(Some(&spec.to_pb())).unwrap(), spec);
        let sized =
            Spec::from_pb(Some(&docker(pb::NetworkMode::NETWORK_MODE_FULL, 1 << 30))).unwrap();
        assert_eq!(sized.docker_storage(), Some(1 << 30));
        assert!(Spec::from_pb(Some(&docker(pb::NetworkMode::NETWORK_MODE_FULL, 1 << 20))).is_err());
        assert_eq!(Spec::default().docker_storage(), None);
    }

    #[test]
    fn labels_are_bounded() {
        let mut labels = BTreeMap::new();
        labels.insert("team".into(), "infra".into());
        validate_labels(&labels).unwrap();
        labels.insert("bad key".into(), String::new());
        assert!(validate_labels(&labels).is_err());
        let many = (0..=MAX_LABELS)
            .map(|i| (format!("k{i}"), String::new()))
            .collect();
        assert!(validate_labels(&many).is_err());
    }

    #[test]
    fn times_are_rfc3339_utc() {
        assert_eq!(rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400, 5), "2000-02-29T00:00:00.005Z");
        assert_eq!(rfc3339(1_767_225_599, 999), "2025-12-31T23:59:59.999Z");
        assert!(now().ends_with('Z'));
    }
}
