use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A provider template, frozen into every creation record. Paths name
/// controller-owned files; no control-plane credential ever reaches a VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub project: String,
    pub zone: String,
    /// Predefined machine type, e.g. `e2-standard-4`. Create-time cpu/memory
    /// overrides resolve to `<family>-custom-<vcpus>-<mib>` of its family.
    #[serde(default = "machine_type")]
    pub machine_type: String,
    /// Boot image: a full/partial URL (`projects/P/global/images/family/F`).
    pub image: String,
    #[serde(default = "disk_type")]
    pub disk_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
    /// Shared VPC network name (or `global/networks/NAME` path), created when absent.
    #[serde(default = "network")]
    pub network: String,
    /// Existing subnetwork (name or `regions/REGION/subnetworks/NAME`); never created.
    /// Omitted: subnetwork `<network>` in the zone's region, created when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subnetwork: Option<String>,
    /// Range of the subnetwork the provider creates when `subnetwork` is omitted.
    #[serde(default = "subnet_range")]
    pub subnet_range: String,
    /// Sources of the `<network>-ssh` rule created when absent; empty with `iap`: IAP's range.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ssh_source_ranges: Vec<String>,
    /// Ephemeral external IPv4. Without it, use `iap`.
    #[serde(default = "yes")]
    pub external_ip: bool,
    /// Tunnel SSH through Identity-Aware Proxy (`gcloud compute start-iap-tunnel`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub iap: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spot: bool,
    /// What GCE does to a preempted Spot VM. `stop` keeps the disk.
    #[serde(default, skip_serializing_if = "SpotTermination::is_stop")]
    pub spot_termination_action: SpotTermination,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_run_duration_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nested_virtualization: bool,
    /// Explicit opt-in: VMs have no service account (and no Google credentials) by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_account: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_tags: Vec<String>,
    #[serde(default = "ssh_user")]
    pub ssh_user: String,
    /// Controller-owned private key; `<path>.pub` is installed via instance metadata.
    pub ssh_private_key_file: PathBuf,
    #[serde(default, skip_serializing_if = "Credentials::is_application_default")]
    pub credentials: Credentials,
    /// Region or multi-region for standard snapshots; default: the zone's region.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_storage_location: Option<String>,
    /// When an instant snapshot gets its durable standard copy.
    #[serde(default, skip_serializing_if = "SnapshotPromotion::is_on_delete")]
    pub snapshot_promotion: SnapshotPromotion,
    /// Provider-resolved create-time overrides, frozen in creation records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_millis: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(default = "timeout")]
    pub timeout_secs: u64,
    /// What this provider is for; shown to the model in `compute.providers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Immutable snapshot ID returned by this provider. Provider-resolved origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpotTermination {
    #[default]
    Stop,
    Delete,
}
impl SpotTermination {
    fn is_stop(&self) -> bool {
        *self == Self::Stop
    }
}

/// `on_delete`: only the zonal instant snapshot until its source disk is
/// about to be deleted. `eager`: start the standard copy right after capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotPromotion {
    #[default]
    OnDelete,
    Eager,
}
impl SnapshotPromotion {
    fn is_on_delete(&self) -> bool {
        *self == Self::OnDelete
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Credentials {
    /// Google's Application Default Credentials on the controller:
    /// `GOOGLE_APPLICATION_CREDENTIALS`, gcloud's ADC file, else the metadata server.
    #[default]
    ApplicationDefault,
    /// `gcloud auth print-access-token` on the controller.
    Gcloud,
    /// A service-account JSON key file (RS256 JWT bearer grant).
    ServiceAccountFile { path: PathBuf },
    /// The GCE metadata server, when the controller itself runs on GCE.
    Metadata,
}
impl Credentials {
    fn is_application_default(&self) -> bool {
        *self == Self::ApplicationDefault
    }
}

fn machine_type() -> String {
    "e2-standard-4".into()
}
fn disk_type() -> String {
    "pd-balanced".into()
}
fn network() -> String {
    "bruh-sandboxes".into()
}
fn subnet_range() -> String {
    "10.210.0.0/24".into()
}
fn ssh_user() -> String {
    "bruh".into()
}
fn yes() -> bool {
    true
}
fn timeout() -> u64 {
    600
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.project.is_empty() && !self.zone.is_empty(),
            "project and zone are required"
        );
        ensure!(
            self.project.len() <= 100
                && self
                    .project
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.:".contains(&b))
                && self
                    .project
                    .bytes()
                    .last()
                    .is_some_and(|b| b.is_ascii_alphanumeric()),
            "invalid GCE project ID"
        );
        ensure!(
            resource_name(&self.zone) && self.zone.matches('-').count() >= 2,
            "invalid GCE zone {:?} (expected e.g. us-central1-a)",
            self.zone
        );
        ensure!(resource_name(&self.machine_type), "invalid machine_type");
        ensure!(resource_name(&self.disk_type), "invalid disk_type");
        ensure!(
            reference(&self.image),
            "image must be an image URL or partial path"
        );
        let network = named(&self.network, &self.project, "networks", None).with_context(|| {
            format!(
                "invalid network {:?} (expected a name or global/networks/NAME in this project)",
                self.network
            )
        })?;
        ensure!(
            network.len() <= 59,
            "network name must be at most 59 characters (its rule is <network>-ssh)"
        );
        if let Some(subnetwork) = &self.subnetwork {
            named(subnetwork, &self.project, "subnetworks", Some(self.region())).with_context(|| {
                format!("invalid subnetwork {subnetwork:?} (expected a name or regions/{}/subnetworks/NAME)", self.region())
            })?;
        }
        ensure!(
            cidr(&self.subnet_range).is_some_and(|(ip, prefix)| ip.is_ipv4()
                && (8..=29).contains(&prefix)
                && canonical(ip, prefix)),
            "subnet_range must be an IPv4 network address with a /8 to /29 prefix, e.g. 10.210.0.0/24"
        );
        for range in &self.ssh_source_ranges {
            ensure!(
                cidr(range).is_some(),
                "invalid ssh_source_ranges entry {range:?} (expected a CIDR range)"
            );
        }
        ensure!(
            self.external_ip || self.iap,
            "without external_ip the VM is only reachable through iap; set one of them"
        );
        if let Some(disk) = self.disk_bytes {
            ensure!(
                disk > 0 && disk % GIB == 0,
                "disk_bytes must be a positive whole number of GiB"
            );
        }
        if let Some(secs) = self.max_run_duration_secs {
            ensure!(
                (30..=120 * 86_400).contains(&secs),
                "max_run_duration_secs must be between 30 s and 120 days"
            );
        }
        for tag in &self.network_tags {
            ensure!(resource_name(tag), "invalid network tag {tag:?}");
        }
        if let Some(account) = &self.service_account {
            ensure!(
                account == "default"
                    || (account.contains('@')
                        && !account.chars().any(|c| c.is_whitespace() || c == '/')),
                "service_account must be an email address or \"default\""
            );
        }
        ensure!(
            !self.ssh_user.is_empty()
                && self.ssh_user.len() <= 32
                && self.ssh_user.as_bytes()[0].is_ascii_lowercase()
                && self.ssh_user.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'_'
                    || b == b'-'),
            "ssh_user must be a lowercase POSIX user name"
        );
        ensure!(
            self.ssh_private_key_file.is_absolute(),
            "ssh_private_key_file must be an absolute controller path"
        );
        if let Credentials::ServiceAccountFile { path } = &self.credentials {
            ensure!(
                path.is_absolute(),
                "credentials path must be an absolute controller path"
            );
        }
        if let Some(location) = &self.snapshot_storage_location {
            ensure!(resource_name(location), "invalid snapshot_storage_location");
        }
        ensure!(self.timeout_secs > 0, "timeout_secs must be positive");
        self.machine_type_name()?;
        if let Some(snapshot) = &self.snapshot {
            let id = crate::snapshots::SnapshotId::parse(snapshot)?;
            ensure!(
                id.project == self.project,
                "snapshot belongs to project {}, not {}",
                id.project,
                self.project
            );
        }
        Ok(())
    }
    pub(crate) fn network_name(&self) -> &str {
        named(&self.network, &self.project, "networks", None).unwrap_or(&self.network)
    }
    pub(crate) fn subnetwork_name(&self) -> &str {
        match &self.subnetwork {
            Some(subnetwork) => named(
                subnetwork,
                &self.project,
                "subnetworks",
                Some(self.region()),
            )
            .unwrap_or(subnetwork),
            None => self.network_name(),
        }
    }
    pub(crate) fn firewall_name(&self) -> String {
        format!("{}-ssh", self.network_name())
    }
    /// Sources for a created SSH rule; `None` when there is no safe default.
    pub(crate) fn ssh_ranges(&self) -> Option<Vec<String>> {
        if !self.ssh_source_ranges.is_empty() {
            Some(self.ssh_source_ranges.clone())
        } else {
            self.iap.then(|| vec![IAP_RANGE.into()])
        }
    }
    pub(crate) fn region(&self) -> &str {
        self.zone
            .rsplit_once('-')
            .map_or(&self.zone, |(region, _)| region)
    }
    /// The machine type to request: the configured one, or a custom shape of
    /// its family when cpu/memory overrides are set.
    /// Third-generation and later families accept only gVNIC network cards.
    pub(crate) fn needs_gvnic(&self) -> bool {
        let family = self.machine_type.split('-').next().unwrap_or_default();
        [
            "n4", "n4a", "n4d", "c3", "c3d", "c4", "c4a", "c4d", "h3", "h4d", "z3", "a3", "a4",
            "m4", "x4",
        ]
        .contains(&family)
    }
    pub(crate) fn machine_type_name(&self) -> Result<String> {
        if self.cpu_millis.is_none() && self.memory_bytes.is_none() {
            return Ok(self.machine_type.clone());
        }
        let family = self.machine_type.split('-').next().unwrap_or_default();
        ensure!(
            ["e2", "n1", "n2", "n2d", "n4"].contains(&family),
            "cpu/memory overrides need a custom-capable machine family (e2, n1, n2, n2d, n4), not {}",
            self.machine_type
        );
        let predefined = predefined_shape(family, &self.machine_type);
        let vcpus = match self.cpu_millis {
            Some(millis) => {
                ensure!(
                    millis > 0 && millis % 1000 == 0,
                    "GCE cpu must be a whole number of vCPUs (multiple of 1000 millis)"
                );
                u64::from(millis / 1000)
            }
            None => {
                predefined
                    .context("set both cpu and memory: the base machine type has no known shape")?
                    .0
            }
        };
        let mib = match self.memory_bytes {
            Some(bytes) => {
                ensure!(
                    bytes > 0 && bytes % (256 * MIB) == 0,
                    "GCE memory must be a positive multiple of 256 MiB"
                );
                bytes / MIB
            }
            None => {
                let per_vcpu = predefined
                    .context("set both cpu and memory: the base machine type has no known shape")?
                    .1;
                (vcpus * per_vcpu).div_ceil(256) * 256
            }
        };
        Ok(if family == "n1" {
            format!("custom-{vcpus}-{mib}")
        } else {
            format!("{family}-custom-{vcpus}-{mib}")
        })
    }
    /// Snapshots are project-global; instant snapshots are zonal but a
    /// clone may always fall back to the standard snapshot.
    pub fn same_snapshot_scope(&self, other: &Self) -> bool {
        self.project == other.project
    }
}

/// Source range of Identity-Aware Proxy TCP forwarding.
pub(crate) const IAP_RANGE: &str = "35.235.240.0/20";
const MIB: u64 = 1 << 20;
pub(crate) const GIB: u64 = 1 << 30;

/// (vCPUs, MiB per vCPU) of a predefined standard/highmem/highcpu type.
fn predefined_shape(family: &str, machine_type: &str) -> Option<(u64, u64)> {
    let mut parts = machine_type.split('-').skip(1);
    let (class, vcpus) = (parts.next()?, parts.next()?.parse::<u64>().ok()?);
    if parts.next().is_some() || vcpus == 0 {
        return None;
    }
    let per_vcpu = match (family, class) {
        ("n1", "standard") => 3840,
        ("n1", "highmem") => 6656,
        ("n1", "highcpu") => 922,
        (_, "standard") => 4096,
        (_, "highmem") => 8192,
        (_, "highcpu") => 1024,
        _ => return None,
    };
    Some((vcpus, per_vcpu))
}

/// A GCE resource name: `[a-z]([-a-z0-9]{0,61}[a-z0-9])?`.
pub(crate) fn resource_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes[0].is_ascii_lowercase()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn reference(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.contains("..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:".contains(&b))
}

/// The resource name in a `NAME`, scoped path, or URL of a resource in this project.
fn named<'a>(value: &'a str, project: &str, kind: &str, region: Option<&str>) -> Option<&'a str> {
    let path = [
        "https://compute.googleapis.com/compute/v1/",
        "https://www.googleapis.com/compute/v1/",
    ]
    .iter()
    .find_map(|base| value.strip_prefix(base))
    .unwrap_or(value);
    let parts: Vec<&str> = path.split('/').collect();
    let rest = match parts.as_slice() {
        ["projects", p, rest @ ..] if *p == project && !rest.is_empty() => rest,
        ["projects", ..] => return None,
        rest => rest,
    };
    let name = match (rest, region) {
        ([name], _) => *name,
        (["global", k, name], None) if *k == kind => *name,
        (["regions", r, k, name], Some(region)) if *r == region && *k == kind => *name,
        _ => return None,
    };
    resource_name(name).then_some(name)
}

fn cidr(value: &str) -> Option<(std::net::IpAddr, u8)> {
    let (ip, prefix) = value.split_once('/')?;
    let ip: std::net::IpAddr = ip.parse().ok()?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let prefix: u8 = prefix.parse().ok()?;
    (prefix <= if ip.is_ipv4() { 32 } else { 128 }).then_some((ip, prefix))
}

fn canonical(ip: std::net::IpAddr, prefix: u8) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => u32::from(v4).checked_shl(u32::from(prefix)).unwrap_or(0) == 0,
        std::net::IpAddr::V6(v6) => u128::from(v6).checked_shl(u32::from(prefix)).unwrap_or(0) == 0,
    }
}
