use crate::{Config, Credentials, Gce, SnapshotPromotion, SpotTermination, fake::Fake};
use bruh_compute::{MutationContext, Provider};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};

const SOURCE: &str = "0f8c2c3e-6d1a-4a7b-9c55-1d2e3f4a5b6c";
const CLONE: &str = "7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";

pub(crate) fn config(dir: &Path) -> Config {
    let key = dir.join("id_ed25519");
    std::fs::write(&key, "PRIVATE").unwrap();
    std::fs::write(
        dir.join("id_ed25519.pub"),
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample bruh\n",
    )
    .unwrap();
    serde_json::from_value(json!({
        "project": "p",
        "zone": "us-central1-a",
        "image": "projects/p/global/images/family/bruh-sandbox",
        "ssh_private_key_file": key,
        "ssh_source_ranges": ["198.51.100.7/32"],
    }))
    .unwrap()
}

pub(crate) fn provider(dir: &Path, config: Config) -> (Arc<Fake>, Gce) {
    let fake = Arc::new(Fake::default());
    let gce = Gce {
        name: "cloud".into(),
        config,
        api: fake.clone(),
        state_dir: dir.join("state"),
        poll: Duration::ZERO,
        sync_timeout: Duration::ZERO,
        promotion_timeout: Duration::from_secs(1800),
        network_ensured: Default::default(),
    };
    (fake, gce)
}

fn fixture() -> (tempfile::TempDir, Arc<Fake>, Gce) {
    let dir = tempfile::tempdir().unwrap();
    let (fake, gce) = provider(dir.path(), config(dir.path()));
    (dir, fake, gce)
}

fn bodies(fake: &Fake, suffix: &str) -> Vec<Value> {
    fake.calls()
        .into_iter()
        .filter(|c| c.method == crate::api::Method::Post && c.path.ends_with(suffix))
        .filter_map(|c| c.body)
        .collect()
}

const NETWORK: [&str; 3] = ["POST networks", "POST subnetworks", "POST firewalls"];

fn after_network(rest: &[&str]) -> Vec<String> {
    NETWORK.iter().chain(rest).map(|s| s.to_string()).collect()
}

fn context(revision: Option<u64>) -> MutationContext {
    MutationContext {
        operation_id: uuid::Uuid::new_v4().to_string(),
        expected_revision: revision,
    }
}

#[test]
fn config_validation_rejects_what_gce_would_and_resolves_custom_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let base = config(dir.path());
    base.validate().unwrap();
    let with = |f: &dyn Fn(&mut Config)| {
        let mut c = base.clone();
        f(&mut c);
        c
    };
    for bad in [
        with(&|c| c.zone = "us-central1".into()),
        with(&|c| c.zone = "US-central1-a".into()),
        with(&|c| c.external_ip = false),
        with(&|c| c.disk_bytes = Some(10 * (1 << 30) + 1)),
        with(&|c| c.max_run_duration_secs = Some(10)),
        with(&|c| c.ssh_private_key_file = "relative".into()),
        with(&|c| c.ssh_user = "Root".into()),
        with(&|c| c.network_tags = vec!["Bad_Tag".into()]),
        with(&|c| c.cpu_millis = Some(1500)),
        with(&|c| c.memory_bytes = Some(1000 << 20)),
        with(&|c| {
            c.machine_type = "c3-standard-4".into();
            c.cpu_millis = Some(2000);
        }),
        with(&|c| {
            c.machine_type = "e2-medium".into();
            c.cpu_millis = Some(2000);
        }),
        with(&|c| {
            c.credentials = Credentials::ServiceAccountFile {
                path: "key.json".into(),
            }
        }),
        with(&|c| c.snapshot = Some("sha256:abc".into())),
        with(&|c| c.snapshot = Some("gce:other:bruh-abc-s-0123:42".into())),
        with(&|c| c.timeout_secs = 0),
        with(&|c| c.network = "projects/other/global/networks/x".into()),
        with(&|c| c.network = "regions/us-central1/networks/x".into()),
        with(&|c| c.network = "n".repeat(60)),
        with(&|c| c.network = "Bad".into()),
        with(&|c| c.subnetwork = Some("regions/europe-west1/subnetworks/x".into())),
        with(&|c| c.subnetwork = Some("global/subnetworks/x".into())),
        with(&|c| c.subnet_range = "10.210.0.1/24".into()),
        with(&|c| c.subnet_range = "10.210.0.0/30".into()),
        with(&|c| c.subnet_range = "fd00::/64".into()),
        with(&|c| c.ssh_source_ranges = vec!["10.0.0.0/33".into()]),
        with(&|c| c.ssh_source_ranges = vec!["203.0.113.7".into()]),
        with(&|c| c.ssh_source_ranges = vec!["nope/8".into()]),
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
    with(&|c| {
        c.external_ip = false;
        c.iap = true;
    })
    .validate()
    .unwrap();
    with(&|c| c.snapshot = Some("gce:p:bruh-abc-s-0123:42".into()))
        .validate()
        .unwrap();
    for network in [
        "corp",
        "global/networks/corp",
        "projects/p/global/networks/corp",
        "https://www.googleapis.com/compute/v1/projects/p/global/networks/corp",
    ] {
        let c = with(&|c| {
            c.network = network.into();
            c.subnetwork = Some("regions/us-central1/subnetworks/corp-sub".into());
            c.ssh_source_ranges = vec!["2001:db8::/32".into(), "203.0.113.7/32".into()];
        });
        c.validate().unwrap();
        assert_eq!(
            (
                c.network_name(),
                c.subnetwork_name(),
                c.firewall_name().as_str()
            ),
            ("corp", "corp-sub", "corp-ssh")
        );
    }
    assert_eq!(base.network_name(), "bruh-sandboxes");
    assert_eq!(base.subnetwork_name(), "bruh-sandboxes");
    assert_eq!(base.subnet_range, "10.210.0.0/24");
    let iap = with(&|c| {
        c.iap = true;
        c.ssh_source_ranges.clear();
    });
    assert_eq!(iap.ssh_ranges(), Some(vec!["35.235.240.0/20".to_string()]));
    let open = with(&|c| c.ssh_source_ranges.clear());
    open.validate().unwrap();
    assert_eq!(open.ssh_ranges(), None, "no default SSH source without iap");
    with(&|c| {
        c.project = "example.com:p".into();
        c.snapshot = Some("gce:example.com:p:bruh-abc-s-0123:42".into());
    })
    .validate()
    .unwrap();
    let shape = |machine: &str, cpu: Option<u32>, memory: Option<u64>| {
        with(&|c| {
            c.machine_type = machine.into();
            c.cpu_millis = cpu;
            c.memory_bytes = memory;
        })
        .machine_type_name()
        .unwrap()
    };
    assert_eq!(shape("e2-standard-4", None, None), "e2-standard-4");
    assert_eq!(shape("e2-standard-4", Some(2000), None), "e2-custom-2-8192");
    assert_eq!(
        shape("e2-standard-4", None, Some(6 << 30)),
        "e2-custom-4-6144"
    );
    assert_eq!(
        shape("n2d-highmem-2", Some(8000), Some(32 << 30)),
        "n2d-custom-8-32768"
    );
    assert_eq!(shape("n1-standard-2", Some(4000), None), "custom-4-15360");
    assert_eq!(
        shape("e2-medium", Some(2000), Some(4 << 30)),
        "e2-custom-2-4096"
    );
    let config: Config = serde_json::from_value(serde_json::to_value(&base).unwrap()).unwrap();
    assert_eq!(config, base);
    assert_eq!(base.region(), "us-central1");
}

#[test]
fn with_resources_and_snapshot_freeze_validated_overrides_without_network() {
    let (_dir, fake, gce) = fixture();
    let gce = gce
        .with_resources(Some(2000), Some(4 << 30), Some(20 << 30), Some(true))
        .unwrap();
    assert_eq!(gce.config.cpu_millis, Some(2000));
    assert_eq!(gce.config.disk_bytes, Some(20 << 30));
    assert!(gce.config.spot);
    assert!(
        gce.clone()
            .with_resources(Some(2500), None, None, None)
            .is_err()
    );
    assert!(gce.clone().with_snapshot(Some("nope".into())).is_err());
    let pinned = gce
        .with_snapshot(Some("gce:p:bruh-abc-s-0123:42".into()))
        .unwrap();
    assert_eq!(
        pinned.config.snapshot.as_deref(),
        Some("gce:p:bruh-abc-s-0123:42")
    );
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn create_is_idempotent_and_never_gives_a_vm_control_plane_credentials() {
    let (_dir, fake, gce) = fixture();
    let first = gce.create(SOURCE).await.unwrap();
    assert_eq!(first.state, "running");
    assert_eq!(first.request_id, SOURCE);
    assert!(
        first
            .id
            .starts_with(&format!("p/us-central1-a/{}{SOURCE}@", gce.prefix()))
    );
    assert_eq!(
        first.filesystem,
        json!({"type": "gce", "disk_type": "pd-balanced", "zone": "us-central1-a"})
    );
    let again = gce.create(SOURCE).await.unwrap();
    assert_eq!(again.id, first.id);
    assert_eq!(fake.mutations(), after_network(&["POST instances"]));
    let body = &bodies(&fake, "/instances")[0];
    assert_eq!(body["name"], format!("{}{SOURCE}", gce.prefix()));
    assert_eq!(
        body["machineType"],
        "zones/us-central1-a/machineTypes/e2-standard-4"
    );
    assert!(body.get("serviceAccounts").is_none());
    assert!(body.get("scheduling").is_none());
    assert_eq!(body["labels"]["bruh-provider"], gce.hash());
    assert_eq!(body["labels"]["bruh-request"], SOURCE);
    assert_eq!(body["labels"]["bruh-revision"], "0");
    assert_eq!(
        body["metadata"]["items"],
        json!([
            {"key": "ssh-keys", "value": "bruh:ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample bruh"},
            {"key": "enable-oslogin", "value": "FALSE"},
            {"key": "enable-guest-attributes", "value": "TRUE"},
        ])
    );
    assert_eq!(
        body["disks"][0],
        json!({"boot": true, "autoDelete": true, "initializeParams": {
            "diskName": body["name"],
            "sourceImage": "projects/p/global/images/family/bruh-sandbox",
            "diskType": "zones/us-central1-a/diskTypes/pd-balanced",
            "labels": {"bruh-provider": gce.hash(), "bruh-request": SOURCE},
        }})
    );
    assert_eq!(
        body["networkInterfaces"][0]["accessConfigs"][0]["type"],
        "ONE_TO_ONE_NAT"
    );
    assert_eq!(
        body["networkInterfaces"][0]["network"],
        "projects/p/global/networks/bruh-sandboxes"
    );
    assert_eq!(
        body["networkInterfaces"][0]["subnetwork"],
        "regions/us-central1/subnetworks/bruh-sandboxes"
    );
    let insert = fake
        .calls()
        .into_iter()
        .find(|c| c.path.ends_with("/instances"))
        .unwrap();
    assert_eq!(
        insert.query,
        [(
            "requestId".to_string(),
            gce.request_uuid(&[SOURCE, "insert"])
        )]
    );
    assert!(uuid::Uuid::parse_str(&insert.query[0].1).is_ok());
    assert_eq!(gce.list().await.unwrap().len(), 1);
    assert_eq!(gce.inspect(SOURCE).await.unwrap().unwrap().id, first.id);
    assert!(gce.inspect(CLONE).await.unwrap().is_none());
}

#[tokio::test]
async fn a_lost_insert_reply_is_retried_under_the_same_request_id() {
    let (_dir, fake, gce) = fixture();
    fake.state.lock().unwrap().lose_reply = Some("instances".into());
    assert!(gce.create(SOURCE).await.is_err());
    gce.create(SOURCE).await.unwrap();
    let inserts: Vec<_> = fake
        .calls()
        .into_iter()
        .filter(|c| c.path.ends_with("/instances") && c.method == crate::api::Method::Post)
        .collect();
    assert_eq!(
        inserts.len(),
        1,
        "the retry found the instance; no second insert"
    );
    let state = fake.state.lock().unwrap();
    assert_eq!(
        state
            .resources
            .keys()
            .filter(|k| k.contains("/instances/"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_failed_insert_does_not_poison_retries_of_the_same_request() {
    let (_dir, fake, gce) = fixture();
    fake.state.lock().unwrap().fail_insert = Some("ZONE_RESOURCE_POOL_EXHAUSTED".into());
    let error = gce.create(SOURCE).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("ZONE_RESOURCE_POOL_EXHAUSTED"),
        "{error:#}"
    );
    gce.create(SOURCE).await.unwrap();
    let inserts: Vec<_> = fake
        .calls()
        .into_iter()
        .filter(|c| c.method == crate::api::Method::Post && c.path.ends_with("/instances"))
        .map(|c| c.query[0].1.clone())
        .collect();
    let deterministic = gce.request_uuid(&[SOURCE, "insert"]);
    assert_eq!(inserts.len(), 3);
    assert_eq!(inserts[..2], [deterministic.clone(), deterministic.clone()]);
    assert_ne!(inserts[2], deterministic);
}

#[tokio::test]
async fn recreating_a_deleted_request_is_not_fooled_by_a_replayed_insert() {
    let (_dir, fake, gce) = fixture();
    gce.create(SOURCE).await.unwrap();
    let snapshot = gce.snapshot(SOURCE, "base").await.unwrap();
    gce.create_from_snapshot(CLONE, &snapshot.id).await.unwrap();
    gce.delete(CLONE).await.unwrap();
    gce.delete(SOURCE).await.unwrap();
    gce.create(SOURCE).await.unwrap();
    assert_eq!(gce.inspect(SOURCE).await.unwrap().unwrap().state, "running");
    gce.create_from_snapshot(CLONE, &snapshot.id).await.unwrap();
    assert_eq!(gce.inspect(CLONE).await.unwrap().unwrap().state, "running");
    let ids = |suffix: &str| -> Vec<String> {
        fake.calls()
            .into_iter()
            .filter(|c| c.method == crate::api::Method::Post && c.path.ends_with(suffix))
            .map(|c| c.query[0].1.clone())
            .collect()
    };
    let deterministic = gce.request_uuid(&[SOURCE, "insert"]);
    let sources: Vec<String> = ids("/instances")
        .into_iter()
        .filter(|id| *id == deterministic)
        .collect();
    assert_eq!(
        sources.len(),
        2,
        "the second create replayed the old insert first"
    );
    let disks = ids("/disks");
    assert_eq!(disks.len(), 3);
    assert_eq!(disks[0], disks[1], "the replayed disk insert");
    assert_ne!(disks[2], disks[0], "then a fresh requestId");
}

#[tokio::test]
async fn spot_custom_shape_and_options_reach_the_instance_body() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path());
    config.spot = true;
    config.spot_termination_action = SpotTermination::Delete;
    config.max_run_duration_secs = Some(3600);
    config.nested_virtualization = true;
    config.network_tags = vec!["bruh-ssh".into()];
    config.service_account = Some("sandbox@p.iam.gserviceaccount.com".into());
    config.external_ip = false;
    config.iap = true;
    config.subnetwork = Some("regions/us-central1/subnetworks/sandboxes".into());
    config.disk_bytes = Some(50 << 30);
    let (fake, gce) = provider(dir.path(), config);
    fake.state.lock().unwrap().resources.insert(
        "projects/p/regions/us-central1/subnetworks/sandboxes".into(),
        json!({"name": "sandboxes", "network": "projects/p/global/networks/bruh-sandboxes"}),
    );
    let gce = gce
        .with_resources(Some(8000), Some(16 << 30), None, None)
        .unwrap();
    gce.create(SOURCE).await.unwrap();
    let body = &bodies(&fake, "/instances")[0];
    assert_eq!(
        body["machineType"],
        "zones/us-central1-a/machineTypes/e2-custom-8-16384"
    );
    assert_eq!(
        body["scheduling"],
        json!({
            "provisioningModel": "SPOT",
            "instanceTerminationAction": "DELETE",
            "automaticRestart": false,
            "onHostMaintenance": "TERMINATE",
            "maxRunDuration": {"seconds": "3600"},
        })
    );
    assert_eq!(
        body["advancedMachineFeatures"],
        json!({"enableNestedVirtualization": true})
    );
    assert_eq!(body["tags"], json!({"items": ["bruh-ssh"]}));
    assert_eq!(
        body["serviceAccounts"][0]["email"],
        "sandbox@p.iam.gserviceaccount.com"
    );
    assert_eq!(
        body["networkInterfaces"],
        json!([{"network": "projects/p/global/networks/bruh-sandboxes", "subnetwork": "regions/us-central1/subnetworks/sandboxes"}])
    );
    assert_eq!(body["disks"][0]["initializeParams"]["diskSizeGb"], "50");

    let mut n4 = gce.clone();
    n4.config.machine_type = "n4-standard-8".into();
    n4.config.cpu_millis = None;
    n4.config.memory_bytes = None;
    n4.create("00000000-0000-4000-8000-0000000000aa")
        .await
        .unwrap();
    let body = bodies(&fake, "/instances").pop().unwrap();
    assert_eq!(
        body["machineType"],
        "zones/us-central1-a/machineTypes/n4-standard-8"
    );
    assert_eq!(body["networkInterfaces"][0]["nicType"], "GVNIC");
    let lifecycle = gce.inspect_lifecycle(SOURCE).await.unwrap().unwrap();
    assert_eq!(lifecycle["spot"], true);
    assert_eq!(lifecycle["termination_action"], "delete");
}

#[tokio::test]
async fn foreign_resources_are_never_adopted_or_deleted() {
    let (_dir, fake, gce) = fixture();
    let name = gce.instance_name(SOURCE).unwrap();
    fake.state.lock().unwrap().resources.insert(
        format!("projects/p/zones/us-central1-a/instances/{name}"),
        json!({"name": name, "id": "1", "status": "RUNNING", "labels": {"owner": "someone"}}),
    );
    for error in [
        gce.create(SOURCE).await.unwrap_err(),
        gce.inspect(SOURCE).await.unwrap_err(),
        gce.delete(SOURCE).await.unwrap_err(),
        gce.pause(SOURCE, &context(None)).await.unwrap_err(),
    ] {
        assert!(error.to_string().contains("not owned"), "{error:#}");
    }
    assert!(gce.list().await.unwrap().is_empty());
    assert!(fake.mutations().is_empty());
    let mut other = gce.clone();
    other.name = "elsewhere".into();
    assert!(other.inspect(SOURCE).await.unwrap().is_none());
}

#[tokio::test]
async fn a_conflicting_spec_on_an_existing_request_is_refused() {
    let (_dir, fake, gce) = fixture();
    gce.create(SOURCE).await.unwrap();
    let mut changed = gce.clone();
    changed.config.machine_type = "e2-standard-8".into();
    let error = changed.create(SOURCE).await.unwrap_err();
    assert!(
        error.to_string().contains("different specification"),
        "{error:#}"
    );
    assert_eq!(fake.mutations(), after_network(&["POST instances"]));
}

#[tokio::test]
async fn by_default_a_snapshot_is_only_a_zonal_instant_snapshot() {
    let (dir, fake, gce) = fixture();
    assert!(
        !serde_json::to_value(&gce.config)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("snapshot_promotion")
    );
    gce.create(SOURCE).await.unwrap();
    let snapshot = gce.snapshot(SOURCE, "base").await.unwrap();
    assert_eq!(
        fake.mutations(),
        after_network(&["POST instances", "POST instantSnapshots"])
    );
    assert_eq!(gce.snapshot(SOURCE, "base").await.unwrap(), snapshot);
    assert_eq!(fake.mutations().len(), 5);
    let residency = gce.inspect_snapshot(&snapshot.id).await.unwrap().unwrap();
    assert_eq!(residency["residency"], "local");
    assert_eq!(residency["promotion"], "on_delete");
    assert_eq!(residency["standard"], json!({"status": "absent"}));
    assert_eq!(residency["instant"]["status"], "READY");
    assert_eq!(residency["instant"]["scope"], "zonal");
    assert_eq!(residency["instant"]["dies_with_source_disk"], true);
    assert_eq!(
        gce.list_snapshots().await.unwrap(),
        std::slice::from_ref(&snapshot)
    );

    let mut config = gce.config.clone();
    config.zone = "us-central1-b".into();
    let (_, mut other) = provider(dir.path(), config);
    other.api = fake.clone();
    other.name = gce.name.clone();
    let error = other
        .create_from_snapshot(CLONE, &snapshot.id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no standard copy"), "{error:#}");
}

#[tokio::test]
async fn eager_promotion_starts_the_standard_copy_without_waiting_for_it() {
    let (_dir, fake, mut gce) = fixture();
    gce.config.snapshot_promotion = SnapshotPromotion::Eager;
    gce.create(SOURCE).await.unwrap();
    fake.state.lock().unwrap().standard_delay = 1000;
    let snapshot = gce.snapshot(SOURCE, "base.v1").await.unwrap();
    assert_eq!(snapshot.name, "base.v1");
    assert_eq!(snapshot.source_request_id, SOURCE);
    let resource = gce.snapshot_resource("base.v1");
    assert!(snapshot.id.starts_with(&format!("gce:p:{resource}:")));
    assert_eq!(
        fake.mutations(),
        after_network(&["POST instances", "POST instantSnapshots", "POST snapshots"])
    );
    let instant = &bodies(&fake, "/instantSnapshots")[0];
    assert_eq!(
        instant["sourceDisk"],
        format!(
            "projects/p/zones/us-central1-a/disks/{}",
            gce.instance_name(SOURCE).unwrap()
        )
    );
    assert_eq!(
        instant["labels"],
        json!({"bruh-provider": gce.hash(), "bruh-source": SOURCE})
    );
    let standard = &bodies(&fake, "/global/snapshots")[0];
    assert_eq!(
        standard["sourceInstantSnapshot"],
        format!("projects/p/zones/us-central1-a/instantSnapshots/{resource}")
    );
    assert_eq!(standard["storageLocations"], json!(["us-central1"]));
    assert!(
        !fake
            .calls()
            .iter()
            .any(|c| c.path.contains("/global/operations/")),
        "the standard snapshot was not waited for"
    );
    let residency = gce.inspect_snapshot(&snapshot.id).await.unwrap().unwrap();
    assert_eq!(residency["residency"], "local");
    assert_eq!(residency["standard"]["status"], "CREATING");
    assert_eq!(residency["instant"]["zone"], "us-central1-a");

    assert_eq!(gce.snapshot(SOURCE, "base.v1").await.unwrap(), snapshot);
    assert_eq!(
        fake.mutations().len(),
        6,
        "a repeated capture recaptures nothing"
    );
    gce.create(CLONE).await.unwrap();
    let error = gce.snapshot(CLONE, "base.v1").await.unwrap_err();
    assert!(error.to_string().contains("different source"), "{error:#}");
    for bad in ["", "Base", "-x", "x.", "a/b", ".."] {
        assert!(gce.snapshot(SOURCE, bad).await.is_err(), "{bad}");
    }
    fake.state.lock().unwrap().finish_all();
    let listed = gce.list_snapshots().await.unwrap();
    assert_eq!(listed, std::slice::from_ref(&snapshot));
    let residency = gce.inspect_snapshot(&snapshot.id).await.unwrap().unwrap();
    assert_eq!(residency["residency"], "local_remote");
}

#[tokio::test]
async fn clones_boot_from_the_instant_snapshot_when_it_is_in_the_zone() {
    let (_dir, fake, gce) = fixture();
    gce.create(SOURCE).await.unwrap();
    fake.state.lock().unwrap().standard_delay = 1000;
    let snapshot = gce.snapshot(SOURCE, "base").await.unwrap();
    let mut ssd = gce.clone();
    ssd.config.disk_type = "pd-ssd".into();
    let clone = ssd.create_from_snapshot(CLONE, &snapshot.id).await.unwrap();
    assert_eq!(clone.state, "running");
    assert_eq!(
        clone.filesystem["disk_type"], "pd-balanced",
        "an instant clone keeps its source disk's type"
    );
    let disk = &bodies(&fake, "/disks")[0];
    assert_eq!(disk["type"], "zones/us-central1-a/diskTypes/pd-balanced");
    let resource = gce.snapshot_resource("base");
    assert_eq!(
        disk["sourceInstantSnapshot"],
        format!("projects/p/zones/us-central1-a/instantSnapshots/{resource}")
    );
    assert!(disk.get("sourceSnapshot").is_none());
    assert_eq!(disk["sizeGb"], "10");
    let instance = bodies(&fake, "/instances").pop().unwrap();
    let disk_path = format!(
        "projects/p/zones/us-central1-a/disks/{}",
        gce.instance_name(CLONE).unwrap()
    );
    assert_eq!(
        instance["disks"],
        json!([{"boot": true, "autoDelete": true, "source": disk_path}])
    );
    let residency = gce.inspect_snapshot(&snapshot.id).await.unwrap().unwrap();
    assert_eq!(
        residency["standard"]["status"], "absent",
        "the clone needs no standard copy"
    );
    let mut small = gce
        .clone()
        .with_snapshot(Some(snapshot.id.clone()))
        .unwrap();
    small.config.disk_bytes = Some(5 << 30);
    let error = small
        .create("3a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("never shrink"), "{error:#}");
}

#[tokio::test]
async fn clones_in_another_zone_fall_back_to_the_standard_snapshot_once_ready() {
    let (dir, fake, mut gce) = fixture();
    gce.config.snapshot_promotion = SnapshotPromotion::Eager;
    gce.create(SOURCE).await.unwrap();
    fake.state.lock().unwrap().standard_delay = 3;
    let snapshot = gce.snapshot(SOURCE, "base").await.unwrap();
    let mut config = gce.config.clone();
    config.zone = "us-central1-b".into();
    config.disk_bytes = Some(20 << 30);
    config.disk_type = "pd-ssd".into();
    let (_, mut other) = provider(dir.path(), config);
    other.api = fake.clone();
    other.name = gce.name.clone();
    other
        .create_from_snapshot(CLONE, &snapshot.id)
        .await
        .unwrap();
    let disk = &bodies(&fake, "/disks")[0];
    assert_eq!(
        disk["sourceSnapshot"],
        format!(
            "projects/p/global/snapshots/{}",
            gce.snapshot_resource("base")
        )
    );
    assert!(disk.get("sourceInstantSnapshot").is_none());
    assert_eq!(disk["sizeGb"], "20");
    assert_eq!(disk["type"], "zones/us-central1-b/diskTypes/pd-ssd");
    assert_eq!(
        other.inspect(CLONE).await.unwrap().unwrap().filesystem["disk_type"],
        "pd-ssd"
    );
    assert_eq!(
        gce.inspect_snapshot(&snapshot.id).await.unwrap().unwrap()["standard"]["status"],
        "READY"
    );
}

#[tokio::test]
async fn deleting_a_source_waits_for_promotion_so_snapshots_survive() {
    let (_dir, fake, gce) = fixture();
    gce.create(SOURCE).await.unwrap();
    fake.state.lock().unwrap().standard_delay = 3;
    let snapshot = gce.snapshot(SOURCE, "base").await.unwrap();
    gce.delete(SOURCE).await.unwrap();
    assert_eq!(
        fake.mutations(),
        after_network(&[
            "POST instances",
            "POST instantSnapshots",
            "POST snapshots",
            "DELETE instantSnapshots/*",
            "DELETE instances/*"
        ])
    );
    let standard = &bodies(&fake, "/global/snapshots")[0];
    assert_eq!(standard["storageLocations"], json!(["us-central1"]));
    assert!(gce.inspect(SOURCE).await.unwrap().is_none());
    assert_eq!(
        gce.list_snapshots().await.unwrap(),
        std::slice::from_ref(&snapshot),
        "the ID survives its instant snapshot"
    );
    let residency = gce.inspect_snapshot(&snapshot.id).await.unwrap().unwrap();
    assert_eq!(residency["residency"], "remote");
    assert!(residency["instant"].is_null());
    gce.create_from_snapshot(CLONE, &snapshot.id).await.unwrap();
    assert!(bodies(&fake, "/disks")[0]["sourceSnapshot"].is_string());
    gce.delete(SOURCE).await.unwrap();
    gce.delete(CLONE).await.unwrap();
    gce.delete_snapshot(&snapshot.id).await.unwrap();
    gce.delete_snapshot(&snapshot.id).await.unwrap();
    assert!(gce.list_snapshots().await.unwrap().is_empty());
    assert!(gce.inspect_snapshot(&snapshot.id).await.unwrap().is_none());
    let left: Vec<String> = fake
        .state
        .lock()
        .unwrap()
        .resources
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        left,
        [
            "projects/p/global/firewalls/bruh-sandboxes-ssh",
            "projects/p/global/networks/bruh-sandboxes",
            "projects/p/regions/us-central1/subnetworks/bruh-sandboxes",
        ],
        "delete never touches the shared network"
    );
}

#[tokio::test]
async fn a_promotion_timeout_refuses_the_delete_and_a_retry_continues_the_same_copy() {
    let (_dir, fake, mut gce) = fixture();
    gce.config.timeout_secs = 1;
    gce.promotion_timeout = Duration::ZERO;
    gce.create(SOURCE).await.unwrap();
    fake.state.lock().unwrap().standard_delay = u32::MAX;
    let snapshot = gce.snapshot(SOURCE, "base").await.unwrap();
    let error = gce.delete(SOURCE).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("refusing to delete the sandbox"),
        "{error:#}"
    );
    assert_eq!(gce.inspect(SOURCE).await.unwrap().unwrap().state, "running");
    assert_eq!(
        gce.inspect_snapshot(&snapshot.id).await.unwrap().unwrap()["residency"],
        "local"
    );
    fake.state.lock().unwrap().finish_all();
    gce.delete(SOURCE).await.unwrap();
    assert!(gce.inspect(SOURCE).await.unwrap().is_none());
    assert_eq!(
        bodies(&fake, "/global/snapshots").len(),
        1,
        "the retry reused the started copy"
    );
    assert_eq!(
        gce.inspect_snapshot(&snapshot.id).await.unwrap().unwrap()["residency"],
        "remote"
    );
}

#[tokio::test]
async fn delete_reclaims_a_leftover_clone_disk_and_snapshot_ids_are_checked() {
    let (_dir, fake, gce) = fixture();
    gce.create(SOURCE).await.unwrap();
    let snapshot = gce.snapshot(SOURCE, "base").await.unwrap();
    let disk = format!(
        "projects/p/zones/us-central1-a/disks/{}",
        gce.instance_name(CLONE).unwrap()
    );
    fake.state.lock().unwrap().resources.insert(
        disk.clone(),
        json!({"name": gce.instance_name(CLONE).unwrap(), "status": "READY", "labels": {"bruh-provider": gce.hash(), "bruh-request": CLONE}}),
    );
    gce.delete(CLONE).await.unwrap();
    assert!(!fake.state.lock().unwrap().resources.contains_key(&disk));
    let forged = snapshot.id.rsplit_once(':').unwrap().0.to_string() + ":999";
    assert!(
        gce.delete_snapshot(&forged)
            .await
            .unwrap_err()
            .to_string()
            .contains("mismatch")
    );
    let foreign = format!("gce:p:bruh-000000000000-s-{}:1", "0".repeat(32));
    assert!(
        gce.delete_snapshot(&foreign)
            .await
            .unwrap_err()
            .to_string()
            .contains("does not belong")
    );
}

#[tokio::test]
async fn lifecycle_mutations_compare_and_swap_the_revision_label() {
    let (_dir, fake, gce) = fixture();
    gce.create(SOURCE).await.unwrap();
    let pause = context(Some(0));
    let op = gce.pause(SOURCE, &pause).await.unwrap();
    assert_eq!(op.id, pause.operation_id);
    assert_eq!(op.state, "completed");
    assert_eq!(op.result.as_ref().unwrap()["revision"], 1);
    assert_eq!(
        gce.inspect(SOURCE).await.unwrap().unwrap().state,
        "suspended"
    );
    let suspend = fake
        .calls()
        .into_iter()
        .find(|c| c.path.ends_with("/suspend"))
        .unwrap();
    assert_eq!(
        suspend.query,
        [("requestId".to_string(), pause.operation_id.clone())]
    );

    let before = fake.mutations().len();
    assert_eq!(gce.pause(SOURCE, &pause).await.unwrap().state, "completed");
    assert_eq!(
        fake.mutations()[before..],
        ["POST instances/*/suspend"],
        "a retry does not bump the revision again"
    );

    let stale = gce.start(SOURCE, &context(Some(0))).await.unwrap_err();
    assert!(stale.to_string().contains("revision conflict"), "{stale:#}");

    let start = gce.start(SOURCE, &context(Some(1))).await.unwrap();
    assert_eq!(start.result.as_ref().unwrap()["action"], "resume");
    assert_eq!(gce.inspect(SOURCE).await.unwrap().unwrap().state, "running");
    let stop = gce
        .suspend_filesystem(SOURCE, &context(Some(2)))
        .await
        .unwrap();
    assert_eq!(stop.state, "completed");
    assert_eq!(
        gce.inspect(SOURCE).await.unwrap().unwrap().state,
        "terminated"
    );
    let restart = gce.start(SOURCE, &context(None)).await.unwrap();
    assert_eq!(restart.result.as_ref().unwrap()["action"], "start");
    assert_eq!(restart.result.as_ref().unwrap()["revision"], 4);

    let lifecycle = gce.inspect_lifecycle(SOURCE).await.unwrap().unwrap();
    assert_eq!(lifecycle["revision"], 4);
    assert_eq!(lifecycle["status"], "running");
    assert_eq!(lifecycle["operation_id"], restart.id);
    assert_eq!(lifecycle["spot"], false);
    assert!(gce.inspect_lifecycle(CLONE).await.unwrap().is_none());

    let found = gce.operation(&stop.id).await.unwrap().unwrap();
    assert_eq!(found.state, "completed");
    assert_eq!(found.result.unwrap()["type"], "stop");
    assert!(
        gce.operation(&uuid::Uuid::new_v4().to_string())
            .await
            .unwrap()
            .is_none()
    );
    assert!(gce.operation("not-a-uuid\" OR x").await.is_err());
    assert!(
        gce.pause(
            SOURCE,
            &MutationContext {
                operation_id: "x".into(),
                expected_revision: None
            }
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn a_concurrent_label_change_fails_the_compare_and_swap() {
    let (_dir, fake, gce) = fixture();
    gce.create(SOURCE).await.unwrap();
    let raw = gce.raw_instance(SOURCE).await.unwrap().unwrap();
    {
        let mut state = fake.state.lock().unwrap();
        let path = format!(
            "projects/p/zones/us-central1-a/instances/{}",
            raw["name"].as_str().unwrap()
        );
        state.resources.get_mut(&path).unwrap()["labelFingerprint"] = "changed".into();
    }
    let mut racing = gce.clone();
    racing.api = Arc::new(Stale {
        inner: gce.api.clone(),
        fingerprint: raw["labelFingerprint"].clone(),
    });
    let error = racing.pause(SOURCE, &context(Some(0))).await.unwrap_err();
    assert!(
        error.to_string().contains("concurrent lifecycle mutation"),
        "{error:#}"
    );
    assert!(!fake.calls().iter().any(|c| c.path.ends_with("/suspend")));
}

/// Serves the instance with an outdated fingerprint, as a racing reader would see it.
struct Stale {
    inner: Arc<dyn crate::api::Api>,
    fingerprint: Value,
}
#[async_trait::async_trait]
impl crate::api::Api for Stale {
    async fn request(
        &self,
        method: crate::api::Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> anyhow::Result<(u16, Value)> {
        let (status, mut value) = self.inner.request(method, path, query, body).await?;
        if method == crate::api::Method::Get
            && path.contains("/instances/")
            && value["labelFingerprint"].is_string()
        {
            value["labelFingerprint"] = self.fingerprint.clone();
        }
        Ok((status, value))
    }
    async fn token(&self) -> anyhow::Result<String> {
        self.inner.token().await
    }
}

#[tokio::test]
async fn a_rejected_action_is_a_failed_operation_not_a_lost_one() {
    let (_dir, _fake, gce) = fixture();
    gce.create(SOURCE).await.unwrap();
    gce.suspend_filesystem(SOURCE, &context(Some(0)))
        .await
        .unwrap();
    let op = gce.pause(SOURCE, &context(Some(1))).await.unwrap();
    assert_eq!(op.state, "failed");
    assert!(op.error.unwrap().contains("cannot suspend"));
}

#[tokio::test]
async fn connect_refuses_a_stopped_vm_and_pins_host_keys_from_guest_attributes() {
    let (dir, fake, gce) = fixture();
    let error = gce.connect(SOURCE).await.err().unwrap();
    assert!(error.to_string().contains("missing"), "{error:#}");
    gce.create(SOURCE).await.unwrap();
    gce.suspend_filesystem(SOURCE, &context(None))
        .await
        .unwrap();
    let error = gce.connect(SOURCE).await.err().unwrap();
    assert!(
        error
            .to_string()
            .contains("terminated; connect does not start it"),
        "{error:#}"
    );
    assert!(!fake.calls().iter().any(|c| c.path.ends_with("/start")));

    let name = gce.instance_name(SOURCE).unwrap();
    let attributes = json!({"queryValue": {"items": [
        {"namespace": "hostkeys", "key": "ssh-ed25519", "value": "AAAAC3NzaC1lZDI1NTE5AAAAIHost"},
        {"namespace": "hostkeys", "key": "ecdsa-sha2-nistp256", "value": "ecdsa-sha2-nistp256 AAAAE2Vj"},
        {"namespace": "hostkeys", "key": "ssh-rsa", "value": "bad value; rm -rf"},
        {"namespace": "other", "key": "ssh-rsa", "value": "AAAAB3"},
    ]}});
    assert_eq!(
        crate::provider::known_hosts_lines(&name, &attributes),
        format!(
            "{name} ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHost\n{name} ecdsa-sha2-nistp256 AAAAE2Vj\n"
        )
    );
    let file = gce.known_hosts(&name);
    assert!(file.starts_with(dir.path().join("state")));
    let ssh = |gce: &Gce, host: &str| crate::access::Ssh {
        options: gce.ssh_options(&name, &file),
        target: format!("bruh@{host}"),
        host: host.into(),
        token: None,
    };
    let guest = [
        "/usr/local/bin/bruh-sandbox-guestd",
        "connect",
        "/run/bruh/guest.sock",
    ];
    let args = ssh(&gce, "203.0.113.7").args(&[], &guest);
    let key = gce.config.ssh_private_key_file.display().to_string();
    let mut expected: Vec<String> = ["-T", "-i", &key].map(String::from).to_vec();
    for option in [
        "IdentitiesOnly=yes".to_string(),
        "BatchMode=yes".into(),
        "StrictHostKeyChecking=yes".into(),
        format!("UserKnownHostsFile={}", file.display()),
        format!("HostKeyAlias={name}"),
        "ServerAliveInterval=10".into(),
        "ConnectTimeout=20".into(),
    ] {
        expected.extend(["-o".into(), option]);
    }
    expected.extend(
        [
            "bruh@203.0.113.7",
            "/usr/local/bin/bruh-sandbox-guestd",
            "connect",
            "/run/bruh/guest.sock",
        ]
        .map(String::from),
    );
    assert_eq!(args, expected);
    let mut iap = gce.clone();
    iap.config.iap = true;
    let args = ssh(&iap, &name).args(&[], &guest);
    assert!(args.contains(&format!(
        "ProxyCommand=gcloud compute start-iap-tunnel {name} 22 --listen-on-stdin --zone us-central1-a --project p --verbosity=warning"
    )));
    assert_eq!(args[args.len() - 4], format!("bruh@{name}"));
    let token = iap.iap_token().await.unwrap().unwrap();
    assert_eq!(*token.lock().unwrap(), "fake-token");
    assert!(gce.iap_token().await.unwrap().is_none());
    iap.config.credentials = crate::Credentials::Gcloud;
    assert!(iap.iap_token().await.unwrap().is_none());
}

/// Hands out the queued token results in order, then repeats the last.
struct Tokens {
    inner: Arc<dyn crate::api::Api>,
    results: std::sync::Mutex<std::collections::VecDeque<Result<String, String>>>,
}
#[async_trait::async_trait]
impl crate::api::Api for Tokens {
    async fn request(
        &self,
        method: crate::api::Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> anyhow::Result<(u16, Value)> {
        self.inner.request(method, path, query, body).await
    }
    async fn token(&self) -> anyhow::Result<String> {
        let mut results = self.results.lock().unwrap();
        let next = if results.len() > 1 {
            results.pop_front().unwrap()
        } else {
            results.front().cloned().unwrap()
        };
        next.map_err(anyhow::Error::msg)
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_iap_token_refresh_is_retried_soon_not_at_the_next_refresh() {
    let (_dir, fake, mut gce) = fixture();
    gce.config.iap = true;
    gce.api = Arc::new(Tokens {
        inner: fake,
        results: std::sync::Mutex::new(
            [
                Ok("first".into()),
                Err("invalid_rapt".into()),
                Ok("fresh".into()),
            ]
            .into(),
        ),
    });
    let token = gce.iap_token().await.unwrap().unwrap();
    let settle = || async {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::sleep(crate::provider::IAP_TOKEN_REFRESH + Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(
        *token.lock().unwrap(),
        "first",
        "the failed refresh keeps the old token"
    );
    tokio::time::sleep(crate::provider::IAP_TOKEN_RETRY).await;
    settle().await;
    assert_eq!(
        *token.lock().unwrap(),
        "fresh",
        "retried after IAP_TOKEN_RETRY, not 20 minutes"
    );
}

#[tokio::test]
async fn connect_gives_up_when_the_guest_never_publishes_host_keys() {
    let (_dir, _fake, mut gce) = fixture();
    gce.config.timeout_secs = 1;
    gce.create(SOURCE).await.unwrap();
    let error = gce.connect(SOURCE).await.err().unwrap();
    assert!(error.to_string().contains("no SSH host keys"), "{error:#}");
}

#[tokio::test]
async fn check_validates_access_without_creating_anything() {
    let (_dir, fake, gce) = fixture();
    let report = gce.check().await.unwrap();
    assert_eq!(report["region"], "us-central1");
    assert_eq!(report["machine_type"], "e2-standard-4");
    assert_eq!(report["connection"], "external_ip");
    assert_eq!(
        report["network"],
        json!({
            "network": {"name": "bruh-sandboxes", "exists": false, "action": "create"},
            "subnetwork": {"name": "bruh-sandboxes", "exists": false, "action": "create"},
            "firewall": {"name": "bruh-sandboxes-ssh", "exists": false, "action": "create"},
        })
    );
    assert!(fake.mutations().is_empty());
    let mut explicit = gce.clone();
    explicit.config.subnetwork = Some("corp-sub".into());
    assert!(
        explicit
            .check()
            .await
            .unwrap_err()
            .to_string()
            .contains("never created")
    );
    gce.create(SOURCE).await.unwrap();
    let report = gce.check().await.unwrap();
    assert_eq!(
        report["network"]["firewall"],
        json!({"name": "bruh-sandboxes-ssh", "exists": true, "action": "use"})
    );
    let mut missing = gce.clone();
    missing.config.ssh_private_key_file = "/nonexistent/key".into();
    assert!(missing.check().await.is_err());
}

#[test]
fn request_ids_are_deterministic_uuids() {
    let (_dir, _fake, gce) = fixture();
    let a = gce.request_uuid(&[SOURCE, "insert"]);
    assert_eq!(a, gce.request_uuid(&[SOURCE, "insert"]));
    assert_ne!(a, gce.request_uuid(&[SOURCE, "delete"]));
    let parsed = uuid::Uuid::parse_str(&a).unwrap();
    assert_eq!(parsed.get_version_num(), 4);
    assert!(gce.instance_name("UPPER").is_err());
    assert!(gce.instance_name(&"a".repeat(46)).is_err());
    assert_eq!(gce.prefix().len(), 18);
    assert_eq!(gce.instance_name(SOURCE).unwrap().len(), 54);
    assert_eq!(gce.snapshot_resource("x").len(), 52);
}

#[tokio::test]
async fn the_shared_network_is_created_once_in_order_and_survives_deletes() {
    let (dir, fake, gce) = fixture();
    gce.create(SOURCE).await.unwrap();
    assert_eq!(fake.mutations(), after_network(&["POST instances"]));
    let posts: Vec<_> = fake
        .calls()
        .into_iter()
        .filter(|c| c.method == crate::api::Method::Post && !c.path.ends_with("/wait"))
        .collect();
    assert_eq!(posts[0].path, "projects/p/global/networks");
    assert_eq!(
        posts[0].body.as_ref().unwrap(),
        &json!({"name": "bruh-sandboxes", "description": "bruh sandboxes (created by the bruh GCE provider)", "autoCreateSubnetworks": false})
    );
    assert_eq!(posts[1].path, "projects/p/regions/us-central1/subnetworks");
    assert_eq!(
        posts[1].body.as_ref().unwrap(),
        &json!({"name": "bruh-sandboxes", "description": "bruh sandboxes (created by the bruh GCE provider)",
            "network": "projects/p/global/networks/bruh-sandboxes", "ipCidrRange": "10.210.0.0/24"})
    );
    assert_eq!(posts[2].path, "projects/p/global/firewalls");
    assert_eq!(
        posts[2].body.as_ref().unwrap(),
        &json!({"name": "bruh-sandboxes-ssh", "description": "bruh sandboxes (created by the bruh GCE provider)",
            "network": "projects/p/global/networks/bruh-sandboxes", "direction": "INGRESS",
            "allowed": [{"IPProtocol": "tcp", "ports": ["22"]}], "sourceRanges": ["198.51.100.7/32"]})
    );
    for (post, part) in posts.iter().zip([
        "projects/p/global/networks/bruh-sandboxes",
        "projects/p/regions/us-central1/subnetworks/bruh-sandboxes",
        "projects/p/global/firewalls/bruh-sandboxes-ssh",
    ]) {
        assert_eq!(
            post.query,
            [("requestId".to_string(), gce.request_uuid(&["ensure", part]))]
        );
    }
    assert!(fake.calls().iter().any(|c| {
        c.path
            .starts_with("projects/p/regions/us-central1/operations/")
            && c.path.ends_with("/wait")
    }));

    let before = fake.calls().len();
    gce.create(CLONE).await.unwrap();
    let calls = &fake.calls()[before..];
    assert!(
        !calls
            .iter()
            .any(|c| ["/networks", "/subnetworks", "/firewalls"]
                .iter()
                .any(|k| c.path.contains(k))),
        "ensured once per provider"
    );

    let (_, mut fresh) = provider(dir.path(), gce.config.clone());
    fresh.api = fake.clone();
    fresh.name = gce.name.clone();
    let third = "3a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
    fresh.create(third).await.unwrap();
    assert_eq!(
        fake.mutations(),
        after_network(&["POST instances", "POST instances", "POST instances"]),
        "existing parts are reused"
    );

    for request in [SOURCE, CLONE, third] {
        gce.delete(request).await.unwrap();
    }
    assert!(
        !fake
            .mutations()
            .iter()
            .any(|m| m.starts_with("DELETE") && !m.starts_with("DELETE instances"))
    );
    assert_eq!(fake.state.lock().unwrap().resources.len(), 3);
}

#[tokio::test]
async fn an_existing_network_is_used_untouched_and_an_explicit_subnetwork_is_never_created() {
    let (_dir, fake, mut gce) = fixture();
    gce.config.network = "global/networks/corp".into();
    gce.config.subnetwork = Some("regions/us-central1/subnetworks/corp-sub".into());
    gce.config.ssh_source_ranges.clear();
    let network = json!({"name": "corp", "autoCreateSubnetworks": true, "description": "operator-made", "labels": {}});
    fake.state
        .lock()
        .unwrap()
        .resources
        .insert("projects/p/global/networks/corp".into(), network.clone());
    let error = gce.create(SOURCE).await.unwrap_err();
    assert!(format!("{error:#}").contains("never created"), "{error:#}");
    assert!(fake.mutations().is_empty());

    let subnet = json!({"name": "corp-sub", "network": "projects/p/global/networks/corp", "ipCidrRange": "10.9.0.0/16"});
    fake.state.lock().unwrap().resources.insert(
        "projects/p/regions/us-central1/subnetworks/corp-sub".into(),
        subnet.clone(),
    );
    let error = gce.create(SOURCE).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("set ssh_source_ranges"),
        "{error:#}"
    );
    assert!(
        fake.mutations().is_empty(),
        "without iap there is no default SSH source"
    );

    let rule = json!({"name": "corp-ssh", "network": "projects/p/global/networks/corp", "sourceRanges": ["0.0.0.0/0"]});
    fake.state
        .lock()
        .unwrap()
        .resources
        .insert("projects/p/global/firewalls/corp-ssh".into(), rule.clone());
    gce.create(SOURCE).await.unwrap();
    assert_eq!(fake.mutations(), ["POST instances"]);
    assert_eq!(
        bodies(&fake, "/instances")[0]["networkInterfaces"][0],
        json!({"network": "projects/p/global/networks/corp", "subnetwork": "regions/us-central1/subnetworks/corp-sub",
            "accessConfigs": [{"type": "ONE_TO_ONE_NAT", "name": "External NAT"}]})
    );
    gce.delete(SOURCE).await.unwrap();
    let state = fake.state.lock().unwrap();
    assert_eq!(state.resources["projects/p/global/networks/corp"], network);
    assert_eq!(
        state.resources["projects/p/regions/us-central1/subnetworks/corp-sub"],
        subnet
    );
    assert_eq!(
        state.resources["projects/p/global/firewalls/corp-ssh"],
        rule
    );
}

#[tokio::test]
async fn an_iap_provider_on_an_existing_network_only_adds_the_missing_rule() {
    let (_dir, fake, mut gce) = fixture();
    gce.config.iap = true;
    gce.config.ssh_source_ranges.clear();
    {
        let mut state = fake.state.lock().unwrap();
        state.resources.insert(
            "projects/p/global/networks/bruh-sandboxes".into(),
            json!({"name": "bruh-sandboxes"}),
        );
        state.resources.insert(
            "projects/p/regions/us-central1/subnetworks/bruh-sandboxes".into(),
            json!({"name": "bruh-sandboxes", "network": "projects/p/global/networks/bruh-sandboxes"}),
        );
    }
    gce.create(SOURCE).await.unwrap();
    assert_eq!(fake.mutations(), ["POST firewalls", "POST instances"]);
    assert_eq!(
        bodies(&fake, "/firewalls")[0]["sourceRanges"],
        json!(["35.235.240.0/20"])
    );
}

#[tokio::test]
async fn a_concurrent_creator_of_a_network_part_is_not_an_error() {
    for kind in ["networks", "subnetworks", "firewalls"] {
        let (_dir, fake, gce) = fixture();
        fake.state.lock().unwrap().race_insert = Some(kind);
        gce.create(SOURCE).await.unwrap();
        assert_eq!(
            fake.mutations(),
            after_network(&["POST instances"]),
            "{kind}"
        );
        assert_eq!(fake.state.lock().unwrap().resources.len(), 5, "{kind}");
    }
}

#[tokio::test]
async fn the_fake_refuses_an_instance_without_its_network() {
    let (_dir, fake, gce) = fixture();
    *gce.network_ensured.lock().await = Some(
        gce.network_parts()
            .iter()
            .map(|p| p.path())
            .collect::<Vec<_>>()
            .join(" "),
    );
    let error = gce.create(SOURCE).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("bruh-sandboxes' was not found"),
        "{error:#}"
    );
    assert_eq!(fake.mutations(), ["POST instances"]);
}
