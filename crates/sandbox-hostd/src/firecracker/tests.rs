//! Offline: everything hostd decides and writes for a microVM, and the two
//! socket protocols against fakes. Launching one needs root, KVM and the
//! binaries (README "Firecracker runtime", live testing).
use super::*;
use crate::network::Attachment;
use std::net::Ipv4Addr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

fn resources(cpu: Option<u32>, memory: Option<u64>) -> RuntimeResources {
    RuntimeResources {
        cpu_millis: cpu,
        memory_bytes: memory,
        disk_bytes: None,
        cpu_request_millis: 0,
        memory_request_bytes: 0,
        pids_limit: 4096,
    }
}

fn attachment() -> Attachment {
    Attachment {
        netns: PathBuf::new(),
        resolv_conf: "nameserver 1.1.1.1\n".into(),
        port: "bsbh0123456789".into(),
        tap: true,
        mac: "02:01:02:03:04:05".into(),
        address: Ipv4Addr::new(10, 88, 0, 2),
        prefix: 16,
        gateway: Ipv4Addr::new(10, 88, 0, 1),
    }
}

#[test]
fn recovery_finds_the_original_cgroup_across_pool_toggles() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let pool = root.join("pool");
    fs::create_dir(&pool).unwrap();
    let direct = root.join("bruh-vm-test");
    let pooled = pool.join("bruh-vm-test");
    assert_eq!(cgroup_paths(root, "test"), [direct.clone(), pooled.clone()]);
    assert_eq!(
        cgroup_paths(&pool, "test"),
        [direct.clone(), pooled.clone()]
    );
    assert!(existing_cgroup(root, "test").unwrap().is_none());
    fs::create_dir(&direct).unwrap();
    assert_eq!(
        existing_cgroup(&pool, "test").unwrap(),
        Some(direct.clone())
    );
    fs::remove_dir(&direct).unwrap();
    fs::create_dir(&pooled).unwrap();
    assert_eq!(existing_cgroup(root, "test").unwrap(), Some(pooled.clone()));
    fs::create_dir(&direct).unwrap();
    assert!(existing_cgroup(root, "test").is_err());
    assert!(existing_cgroup(&pool, "test").is_err());
    fs::remove_dir(&direct).unwrap();
    fs::remove_dir(&pooled).unwrap();
    std::os::unix::fs::symlink(root.join("absent"), &direct).unwrap();
    assert!(
        existing_cgroup(&pool, "test").is_err(),
        "reject even a dangling symlink"
    );
}

#[test]
fn limits_round_vcpus_up_and_throttle_with_the_quota() {
    let limits = VmLimits::of(&resources(Some(2500), Some(4 << 30)), 128 << 20).unwrap();
    assert_eq!(
        limits,
        VmLimits {
            vcpus: 3,
            memory_mib: 4096,
            cpu_quota: 250_000,
            cpu_weight: crate::resources::cpu_weight(2500),
            cgroup_memory: (4 << 30) + (128 << 20),
            cgroup_memory_low: (4 << 30) + (128 << 20),
        }
    );
    let defaults = VmLimits::of(&resources(None, None), 0).unwrap();
    assert_eq!((defaults.vcpus, defaults.memory_mib), (1, 2048));
    assert_eq!(defaults.cpu_quota, 100_000);
    assert_eq!(
        VmLimits::of(&resources(Some(500), None), 0).unwrap().vcpus,
        1
    );
    assert_eq!(
        VmLimits::of(&resources(Some(1_000_000), None), 0)
            .unwrap()
            .vcpus,
        MAX_VCPUS
    );
    assert!(VmLimits::of(&resources(None, Some(64 << 20)), 0).is_err());
    assert!(VmLimits::of(&resources(Some(0), None), 0).is_err());
    let controls = limits.controls();
    assert!(controls.contains(&("cpu.max", "250000 100000".into())));
    assert!(controls.contains(&("memory.swap.max", "0".into())));
    assert!(controls.contains(&("pids.max", VMM_PIDS.to_string())));
}

#[test]
fn requests_set_weights_and_protection_without_changing_the_virtual_machine() {
    let caps = resources(Some(4000), Some(4 << 30));
    let mut requested = caps.clone();
    requested.cpu_request_millis = 1000;
    requested.memory_request_bytes = 1 << 30;
    let limits = VmLimits::of(&requested, 128 << 20).unwrap();
    let defaults = VmLimits::of(&caps, 128 << 20).unwrap();
    assert_eq!(limits.vcpus, defaults.vcpus);
    assert_eq!(limits.memory_mib, defaults.memory_mib);
    assert_eq!(limits.cpu_quota, defaults.cpu_quota);
    assert_eq!(limits.cgroup_memory, defaults.cgroup_memory);
    assert!(limits.cpu_weight < defaults.cpu_weight);
    assert_eq!(limits.cgroup_memory_low, (1 << 30) + (128 << 20));
    assert!(
        limits
            .controls()
            .contains(&("cpu.weight", limits.cpu_weight.to_string()))
    );
    assert!(
        limits
            .controls()
            .contains(&("memory.low", limits.cgroup_memory_low.to_string()))
    );
    assert!(
        !limits
            .controls()
            .iter()
            .any(|(name, _)| *name == "memory.high")
    );
    requested.memory_request_bytes += 123;
    let rounded = VmLimits::of(&requested, (128 << 20) + 7).unwrap();
    assert_eq!(rounded.cgroup_memory_low, (1 << 30) + (128 << 20));
    assert_eq!(rounded.cgroup_memory, (4 << 30) + (128 << 20));
    requested.cpu_request_millis = 4001;
    assert!(VmLimits::of(&requested, 0).is_err());
    requested.cpu_request_millis = 1000;
    requested.memory_request_bytes = (4 << 30) + 1;
    assert!(VmLimits::of(&requested, 0).is_err());
}

#[test]
fn the_vm_config_names_jail_paths_and_only_a_full_sandbox_gets_a_nic() {
    let limits = VmLimits::of(&resources(Some(2000), Some(1 << 30)), 0).unwrap();
    let config = vm_config(limits, None, &boot_args(""), false, false);
    assert_eq!(config["boot-source"]["kernel_image_path"], "/vmlinux");
    assert_eq!(config["boot-source"]["initrd_path"], "/initrd.cpio");
    assert_eq!(config["machine-config"]["vcpu_count"], 2);
    assert_eq!(config["machine-config"]["mem_size_mib"], 1024);
    assert_eq!(config["vsock"]["uds_path"], "/run/v.sock");
    let drives = config["drives"].as_array().unwrap();
    assert_eq!(drives[0]["path_on_host"], "/rootfs.ext4");
    assert_eq!(drives[0]["is_read_only"], false);
    assert_eq!(drives[0]["cache_type"], "Unsafe");
    assert_eq!(drives[0]["discard"], true, "trimmed blocks become holes");
    assert_eq!(
        drives[0]["io_engine"], "Sync",
        "Firecracker 1.17 refuses discard with Async (DiscardAsyncUnsupported)"
    );
    assert!(
        drives[1].get("io_engine").is_none(),
        "the config drive keeps the default"
    );
    assert_eq!(drives[1]["path_on_host"], "/config.img");
    assert_eq!(drives[1]["is_read_only"], true);
    assert!(drives.iter().all(|d| d["is_root_device"] == false));
    assert!(config.get("network-interfaces").is_none());

    let config = vm_config(
        limits,
        Some(&attachment()),
        &boot_args("ipv6.disable=1"),
        true,
        false,
    );
    assert_eq!(config["drives"][0]["cache_type"], "Writeback");
    let nic = &config["network-interfaces"][0];
    assert_eq!(nic["host_dev_name"], "bsbh0123456789");
    assert_eq!(nic["guest_mac"], "02:01:02:03:04:05");
    let args = config["boot-source"]["boot_args"].as_str().unwrap();
    assert!(args.starts_with("console=ttyS0 reboot=k panic=1 pci=off"));
    assert!(args.ends_with(" ipv6.disable=1"));
    assert!(
        !args.contains(" -- "),
        "init arguments would swallow Firecracker's"
    );
}

#[test]
fn balloon_is_opt_in_and_starts_empty_with_stats_and_oom_deflation() {
    assert!(!FirecrackerConfig::default().balloon);
    let limits = VmLimits::of(&resources(None, None), 0).unwrap();
    assert!(
        vm_config(limits, None, "", false, false)
            .get("balloon")
            .is_none()
    );
    assert_eq!(
        vm_config(limits, None, "", false, true)["balloon"],
        json!({
            "amount_mib": 0,
            "deflate_on_oom": true,
            "stats_polling_interval_s": 1,
        })
    );
}

#[test]
fn the_jailer_gets_its_identity_and_firecracker_its_config() {
    let config = FirecrackerConfig::default();
    let id = "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a";
    // A restore's VMM waits for its snapshot instead of booting.
    let waiting = jailer_args(&config, id, Path::new("/b/jail"), false);
    assert!(!waiting.iter().any(|a| a == "--config-file"));
    assert!(waiting.ends_with(&[
        "--api-sock".into(),
        "/run/firecracker.socket".into(),
        "--level".into(),
        "Warning".into()
    ]));
    let args = jailer_args(&config, id, Path::new("/b/jail"), true);
    let split = args.iter().position(|a| a == "--").unwrap();
    assert_eq!(
        args[..split],
        [
            "--id",
            "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a",
            "--exec-file",
            "/usr/local/bin/firecracker",
            "--uid",
            "61000",
            "--gid",
            "61000",
            "--chroot-base-dir",
            "/b/jail",
            "--new-pid-ns",
        ]
    );
    assert_eq!(
        args[split + 1..],
        [
            "--config-file",
            "/vm.json",
            "--api-sock",
            "/run/firecracker.socket",
            "--level",
            "Warning"
        ]
    );
}

#[test]
fn config_defaults_and_refusals() {
    let config: FirecrackerConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(config, FirecrackerConfig::default());
    assert_eq!(config.disk_bytes, 32 << 30);
    assert_eq!(config.exec_name().unwrap(), "firecracker");
    config.validate().unwrap();
    assert!(serde_json::from_str::<FirecrackerConfig>(r#"{"kernal":"/x"}"#).is_err());
    for bad in [
        r#"{"uid":0}"#,
        r#"{"gid":0}"#,
        r#"{"disk_bytes":1048576}"#,
        r#"{"disk_bytes":1073741825}"#,
        r#"{"disk_bytes":9223372036854775808}"#,
        r#"{"boot_args":"quiet -- sh"}"#,
        r#"{"kernel":"vmlinux"}"#,
    ] {
        let config: FirecrackerConfig = serde_json::from_str(bad).unwrap();
        assert!(config.validate().is_err(), "{bad}");
    }
}

/// Disk preparation needs neither a real VMM nor privileged ownership changes.
pub(super) fn disk_runtime(directory: &Path, default_bytes: u64) -> Firecracker {
    let metadata = fs::metadata(directory).unwrap();
    Firecracker {
        inner: Arc::new(Inner {
            config: FirecrackerConfig {
                uid: metadata.uid(),
                gid: metadata.gid(),
                disk_bytes: default_bytes,
                ..FirecrackerConfig::default()
            },
            paths: Paths::under(directory, Path::new("/unused"), &directory.join("cgroups")),
            asset_id: String::new(),
            kernel: PathBuf::new(),
            initrd: PathBuf::new(),
            operations: OperationLocks::default(),
            reapers: StdMutex::default(),
            verified: StdMutex::default(),
            running: StdMutex::default(),
            frozen: StdMutex::default(),
            balloons: StdMutex::default(),
            watches: StdMutex::default(),
            exits: broadcast::channel(128).0,
            observation_fixture: None,
        }),
    }
}

#[tokio::test]
async fn owned_firecracker_observation_revalidates_real_bundle_and_writer_evidence() {
    use crate::runtime::owned_observation_tests;
    owned_observation_tests::assert_contract(|state| {
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = disk_runtime(directory.path(), 1 << 30);
        let (handle, evidence) = owned_observation_tests::prepare(
            runtime.bundle("inc-a"),
            runtime.cgroup("inc-a"),
            SECURITY_PROFILE,
            json!({"state": if state == "running" { "Running" } else { "Paused" }}),
        );
        Arc::get_mut(&mut runtime.inner)
            .unwrap()
            .observation_fixture = Some(evidence.clone());
        runtime.inner.watches.lock().unwrap().insert(
            handle.id.clone(),
            ExitWatch::for_observation_test(handle.clone(), evidence.process.clone()).unwrap(),
        );
        owned_observation_tests::Fixture {
            _directory: directory,
            runtime: Arc::new(runtime),
            handle,
            evidence,
        }
    })
    .await;
}

#[tokio::test]
async fn observations_do_not_block_on_other_vms_or_claim_orphan_cgroups() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = disk_runtime(directory.path(), 1 << 30);
    let other = runtime.inner.operations.lock("inc-b").await;
    assert_eq!(
        runtime.observe("inc-a").await.unwrap(),
        RuntimeObservation::Absent
    );
    let own = runtime.inner.operations.lock("inc-a").await;
    assert!(matches!(
        runtime.observe("inc-a").await.unwrap(),
        RuntimeObservation::Unknown { .. }
    ));
    drop(own);
    drop(other);
    fs::create_dir_all(runtime.cgroup("inc-a")).unwrap();
    fs::write(
        runtime.cgroup("inc-a").join("cgroup.events"),
        "populated 0\n",
    )
    .unwrap();
    assert!(matches!(
        runtime.observe("inc-a").await.unwrap(),
        RuntimeObservation::IdentityMismatch { .. }
    ));
}

#[tokio::test]
async fn stale_vsock_and_pid_files_are_not_running_or_writer_absence_proof() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = disk_runtime(directory.path(), 1 << 30);
    let chroot = runtime.chroot("inc-a").unwrap();
    fs::create_dir_all(chroot.join("run")).unwrap();
    let socket = UnixListener::bind(chroot.join(VSOCK_SOCKET)).unwrap();
    fs::write(
        chroot.join("firecracker.pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    assert!(
        matches!(
            runtime.observe("inc-a").await.unwrap(),
            RuntimeObservation::Unknown { .. } | RuntimeObservation::IdentityMismatch { .. }
        ),
        "undecodable ownership is not safe to adopt, stop or replace"
    );
    drop(socket);
}

#[tokio::test]
async fn live_owned_vmm_pidfd_prevents_absence_even_when_its_files_are_missing() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = disk_runtime(directory.path(), 1 << 30);
    let handle = RuntimeHandle {
        id: "inc-a".into(),
        bundle: runtime.bundle("inc-a"),
        cgroup: runtime.cgroup("inc-a"),
        asset_id: String::new(),
        bundle_inode: 1,
        cgroup_inode: 2,
        profile: SECURITY_PROFILE.into(),
    };
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id() as i32, 0) };
    assert!(raw >= 0);
    runtime
        .watch_exit(&handle, unsafe { OwnedFd::from_raw_fd(raw as i32) })
        .unwrap();
    assert!(matches!(
        runtime.observe("inc-a").await.unwrap(),
        RuntimeObservation::Unknown { .. }
    ));
    runtime.inner.watches.lock().unwrap().remove("inc-a");
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id() as i32, 0) };
    assert!(raw >= 0);
    runtime.inner.reapers.lock().unwrap().insert(
        "inc-a".into(),
        vec![unsafe { OwnedFd::from_raw_fd(raw as i32) }],
    );
    assert!(matches!(
        runtime.observe("inc-a").await.unwrap(),
        RuntimeObservation::Unknown { .. }
    ));
}

#[tokio::test]
async fn cold_disk_preserves_legacy_capacity_and_only_grows_explicitly() {
    let dir = tempfile::tempdir().unwrap();
    let rootfs = dir.path().join("rootfs");
    let disk = dir.path().join(DISK);
    let file = File::create(&disk).unwrap();
    file.set_len(2 << 30).unwrap();
    for default_bytes in [1 << 30, 32 << 30] {
        let runtime = disk_runtime(dir.path(), default_bytes);
        assert_eq!(runtime.disk(&rootfs, None, false).await.unwrap(), disk);
        assert_eq!(file.metadata().unwrap().len(), 2 << 30);
        runtime.disk(&rootfs, Some(2 << 30), false).await.unwrap();
        assert_eq!(file.metadata().unwrap().len(), 2 << 30);
    }
    let runtime = disk_runtime(dir.path(), 32 << 30);
    runtime.disk(&rootfs, Some(3 << 30), false).await.unwrap();
    assert_eq!(file.metadata().unwrap().len(), 3 << 30);
    let error = runtime
        .disk(&rootfs, Some(2 << 30), false)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("cannot shrink"));
    assert_eq!(file.metadata().unwrap().len(), 3 << 30);
}

#[tokio::test]
async fn memory_restore_never_builds_or_resizes_a_disk() {
    let dir = tempfile::tempdir().unwrap();
    let rootfs = dir.path().join("rootfs");
    let disk = dir.path().join(DISK);
    let runtime = disk_runtime(dir.path(), 32 << 30);
    for selected in [None, Some(2 << 30)] {
        let error = runtime.disk(&rootfs, selected, true).await.unwrap_err();
        assert!(error.to_string().contains("requires an existing root disk"));
        assert!(!disk.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
    let file = File::create(&disk).unwrap();
    file.set_len(2 << 30).unwrap();
    runtime.disk(&rootfs, None, true).await.unwrap();
    runtime.disk(&rootfs, Some(2 << 30), true).await.unwrap();
    for selected in [1 << 30, 3 << 30] {
        let error = runtime
            .disk(&rootfs, Some(selected), true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exact root disk capacity"));
        assert_eq!(file.metadata().unwrap().len(), 2 << 30);
    }
}

#[tokio::test]
async fn inherited_unaligned_disk_capacity_is_preserved_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let rootfs = dir.path().join("rootfs");
    let disk = dir.path().join(DISK);
    let runtime = disk_runtime(dir.path(), 32 << 30);
    let file = File::create(&disk).unwrap();
    let legacy_bytes = (1 << 30) + 1;
    file.set_len(legacy_bytes).unwrap();
    for selected in [None, Some(legacy_bytes)] {
        for restore in [false, true] {
            runtime.disk(&rootfs, selected, restore).await.unwrap();
            assert_eq!(file.metadata().unwrap().len(), legacy_bytes);
        }
    }
    // Changing capacity still requires alignment, even on a legacy disk.
    let error = runtime
        .disk(&rootfs, Some(legacy_bytes + 1), false)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("aligned"));
    assert_eq!(file.metadata().unwrap().len(), legacy_bytes);
    runtime.disk(&rootfs, Some(2 << 30), false).await.unwrap();
    assert_eq!(file.metadata().unwrap().len(), 2 << 30);
}

#[tokio::test]
async fn existing_disk_capacity_must_still_meet_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let rootfs = dir.path().join("rootfs");
    let disk = dir.path().join(DISK);
    let runtime = disk_runtime(dir.path(), 32 << 30);
    let file = File::create(&disk).unwrap();
    for bytes in [0, (1 << 30) - 1] {
        file.set_len(bytes).unwrap();
        for selected in [None, Some(bytes), Some(2 << 30)] {
            for restore in [false, true] {
                let error = runtime.disk(&rootfs, selected, restore).await.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("invalid existing root disk capacity")
                );
                assert_eq!(file.metadata().unwrap().len(), bytes);
            }
        }
    }
    assert!(validate_disk_bounds(1 << 63).is_err());
}

#[tokio::test]
async fn disk_capacity_validation_precedes_disk_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let rootfs = dir.path().join("rootfs");
    let disk = dir.path().join(DISK);
    let runtime = disk_runtime(dir.path(), 32 << 30);
    let file = File::create(&disk).unwrap();
    file.set_len(2 << 30).unwrap();
    for bytes in [
        0,
        (1 << 30) - 4096,
        (1 << 30) + 1,
        (2 << 30) + 1,
        1 << 63,
        u64::MAX,
    ] {
        for restore in [false, true] {
            let error = runtime
                .disk(&rootfs, Some(bytes), restore)
                .await
                .unwrap_err();
            let expected = if restore {
                "exact root disk capacity"
            } else {
                "disk_bytes"
            };
            assert!(error.to_string().contains(expected));
            assert_eq!(file.metadata().unwrap().len(), 2 << 30);
        }
        let error = runtime.build_disk(&rootfs, Some(bytes)).await.unwrap_err();
        assert!(error.to_string().contains("disk_bytes"));
        assert_eq!(file.metadata().unwrap().len(), 2 << 30);
    }
    validate_disk_bytes(1 << 30).unwrap();
    validate_disk_bytes((i64::MAX as u64) & !4095).unwrap();
}

#[test]
fn mkfs_copies_the_tree_into_a_sparse_image() {
    let args = mkfs_args(
        Path::new("/w/bundle/rootfs"),
        Path::new("/w/bundle/.disk"),
        (1, 47),
    );
    assert!(args.windows(2).any(|w| w == ["-O", "^orphan_file"]));
    assert_eq!(
        args[args.len() - 3..],
        ["-d", "/w/bundle/rootfs", "/w/bundle/.disk"]
    );
    assert!(args.iter().any(|a| a.contains("lazy_journal_init=1")));
    let old = mkfs_args(Path::new("/r"), Path::new("/i"), (1, 46));
    assert!(!old.iter().any(|a| a.contains("orphan_file")));
    assert_eq!(
        parse_mkfs_version("mke2fs 1.47.4 (6-Mar-2025)\n\tUsing EXT2FS Library version 1.47.4\n"),
        Some((1, 47))
    );
    assert_eq!(
        parse_mkfs_version("mke2fs 1.42.9 (28-Dec-2013)"),
        Some((1, 42))
    );
    assert_eq!(parse_mkfs_version("busybox mkfs"), None);
}

#[test]
fn versions_must_be_firecracker_v1() {
    assert_eq!(
        parse_version(
            "Firecracker v1.13.1\n\nSupported snapshot data format versions: v5.0.0\n",
            "Firecracker"
        )
        .unwrap(),
        "v1.13.1"
    );
    assert_eq!(
        parse_version("Jailer v1.13.1\n", "Jailer").unwrap(),
        "v1.13.1"
    );
    assert!(parse_version("Firecracker v2.0.0\n", "Firecracker").is_err());
    assert!(parse_version("runsc version x\n", "Firecracker").is_err());
    assert!(parse_version("", "Jailer").is_err());
}

#[test]
fn the_initramfs_holds_the_guest_daemon_as_init_and_a_console() {
    let bytes = initramfs(b"\x7fELF guestd");
    let entries = cpio::tests::entries(&bytes);
    let find = |name: &str| entries.iter().find(|e| e.0 == name).unwrap();
    assert_eq!(find("init").1, 0o100555);
    assert_eq!(find("init").3, b"\x7fELF guestd");
    assert_eq!(find("dev/console").1, 0o020600);
    assert_eq!(find("dev/console").2, (5, 1));
    // Parents before children, as the kernel unpacks in order.
    let dev = entries.iter().position(|e| e.0 == "dev").unwrap();
    let console = entries.iter().position(|e| e.0 == "dev/console").unwrap();
    assert!(dev < console);
}

#[test]
fn sealing_publishes_once_by_digest_and_detects_damage() {
    let dir = tempfile::tempdir().unwrap();
    let first = seal(b"kernel bytes", dir.path(), ".vmlinux").unwrap();
    assert_eq!(
        first.file_name().unwrap().to_str().unwrap(),
        format!("{:x}.vmlinux", Sha256::digest(b"kernel bytes"))
    );
    assert_eq!(fs::metadata(&first).unwrap().mode() & 0o7777, 0o444);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    // A published file is re-verified only if root owns it.
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    assert_eq!(
        seal(b"kernel bytes", dir.path(), ".vmlinux").unwrap(),
        first
    );
    fs::remove_file(&first).unwrap();
    fs::write(&first, b"other bytes").unwrap();
    fs::set_permissions(&first, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(seal(b"kernel bytes", dir.path(), ".vmlinux").is_err());
}

/// One fake API connection: answers `response` and reports the request.
async fn fake_api(listener: UnixListener, response: &'static [u8]) -> String {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    loop {
        let mut chunk = [0; 1024];
        let read = stream.read(&mut chunk).await.unwrap();
        request.extend_from_slice(&chunk[..read]);
        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            if request.len() >= end + 4 + length {
                break;
            }
        }
    }
    // Split, as a socket may deliver it.
    let (a, b) = response.split_at(response.len() / 2);
    stream.write_all(a).await.unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    stream.write_all(b).await.unwrap();
    String::from_utf8(request).unwrap()
}

#[tokio::test]
async fn the_api_client_sends_json_and_reads_firecrackers_answers() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("api.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(fake_api(
        listener,
        b"HTTP/1.1 204 No Content\r\nServer: Firecracker API\r\nConnection: keep-alive\r\n\r\n",
    ));
    let value = api::call(
        &socket,
        "PATCH",
        "/vm",
        Some(&json!({"state": "Paused"})),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(value.is_null());
    let request = server.await.unwrap();
    assert!(request.starts_with("PATCH /vm HTTP/1.1\r\n"), "{request}");
    assert!(request.contains("Content-Type: application/json\r\n"));
    assert!(
        request.ends_with("\r\n\r\n{\"state\":\"Paused\"}"),
        "{request}"
    );

    let listener = UnixListener::bind(dir.path().join("b.sock")).unwrap();
    let body = br#"{"id":"x","state":"Paused","vmm_version":"1.13.1","app_name":"Firecracker"}"#;
    let response: &'static [u8] = Box::leak(
        [
            format!(
                "HTTP/1.1 200 \r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
            body,
        ]
        .concat()
        .into_boxed_slice(),
    );
    let server = tokio::spawn(fake_api(listener, response));
    let value = api::call(
        &dir.path().join("b.sock"),
        "GET",
        "/",
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(value["state"], "Paused");
    assert!(server.await.unwrap().starts_with("GET / HTTP/1.1\r\n"));

    let listener = UnixListener::bind(dir.path().join("c.sock")).unwrap();
    let fault =
        br#"{"fault_message":"The requested operation is not supported in the current state."}"#;
    let response: &'static [u8] = Box::leak(
        [
            format!("HTTP/1.1 400 \r\nContent-Length: {}\r\n\r\n", fault.len()).as_bytes(),
            fault,
        ]
        .concat()
        .into_boxed_slice(),
    );
    tokio::spawn(fake_api(listener, response));
    let error = api::call(
        &dir.path().join("c.sock"),
        "PUT",
        "/actions",
        Some(&json!({"action_type": "SendCtrlAltDel"})),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("(400)") && message.contains("not supported in the current state"),
        "{message}"
    );
}

/// Firecracker's host side of vsock: `CONNECT port\n`, `OK n\n`, then the
/// guest's bytes; a port nobody listens on closes the connection.
async fn fake_vsock(listener: UnixListener, listening: u32) {
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut line = Vec::new();
            loop {
                let mut byte = [0];
                if stream.read(&mut byte).await.unwrap() == 0 {
                    return;
                }
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
            }
            let port: u32 = String::from_utf8(line)
                .unwrap()
                .strip_prefix("CONNECT ")
                .unwrap()
                .parse()
                .unwrap();
            if port != listening {
                return;
            }
            // The guest's first bytes arrive with the acknowledgement.
            stream.write_all(b"OK 1073741824\nhello").await.unwrap();
            let mut echo = [0; 5];
            stream.read_exact(&mut echo).await.unwrap();
            stream.write_all(&echo).await.unwrap();
        });
    }
}

#[tokio::test]
async fn vsock_connections_hand_over_the_stream_after_the_handshake() {
    let dir = tempfile::tempdir().unwrap();
    // Deeper than sun_path allows, like a jail's run/v.sock.
    let deep = dir.path().join("x".repeat(60)).join("y".repeat(60));
    fs::create_dir_all(&deep).unwrap();
    let socket = deep.join("v.sock");
    let listener = {
        let directory = File::open(&deep).unwrap();
        let short = format!("/proc/self/fd/{}/v.sock", directory.as_raw_fd());
        UnixListener::bind(short).unwrap()
    };
    tokio::spawn(fake_vsock(listener, vm::GUEST_PORT));
    assert!(socket.as_os_str().len() > 108);
    let mut stream = api::connect_vsock(&socket, vm::GUEST_PORT).await.unwrap();
    let mut greeting = [0; 5];
    stream.read_exact(&mut greeting).await.unwrap();
    assert_eq!(&greeting, b"hello");
    stream.write_all(b"12345").await.unwrap();
    let mut echo = [0; 5];
    stream.read_exact(&mut echo).await.unwrap();
    assert_eq!(&echo, b"12345");
    let error = api::connect_vsock(&socket, vm::CONTROL_PORT)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("does not listen on vsock port 1025"),
        "{error:#}"
    );
}

#[test]
fn a_console_tail_is_bounded_and_absent_when_empty() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(console_tail(dir.path()), "");
    fs::write(dir.path().join(CONSOLE), "  \n").unwrap();
    assert_eq!(console_tail(dir.path()), "");
    let mut log = "x".repeat(10_000);
    log.push_str("\nKernel panic - not syncing: VFS\n");
    fs::write(dir.path().join(CONSOLE), &log).unwrap();
    let tail = console_tail(dir.path());
    assert!(
        tail.len() < 2100 && tail.ends_with("not syncing: VFS"),
        "{tail}"
    );
}

#[tokio::test]
async fn the_console_keeps_the_first_megabyte() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(CONSOLE);
    let (reader, writer) = pipe().unwrap();
    spawn_console(reader, &path).unwrap();
    let mut writer = File::from(writer);
    let chunk = vec![b'a'; 256 * 1024];
    // The reader runs on this test's runtime: never block it.
    let writing = std::thread::spawn(move || {
        for _ in 0..6 {
            writer.write_all(&chunk).unwrap();
        }
    });
    while !writing.is_finished() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for _ in 0..200 {
        if fs::metadata(&path).unwrap().len() == CONSOLE_LIMIT {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fs::metadata(&path).unwrap().len(), CONSOLE_LIMIT);
}

#[test]
fn no_drive_combines_discard_with_the_async_engine() {
    for (writeback, balloon) in [(false, false), (true, true)] {
        let limits = VmLimits::of(&resources(None, None), 0).unwrap();
        let config = vm_config(limits, None, &boot_args(""), writeback, balloon);
        for drive in config["drives"].as_array().unwrap() {
            assert!(
                !(drive["discard"] == true && drive["io_engine"] == "Async"),
                "Firecracker 1.17 refuses this drive: {drive}"
            );
        }
    }
}

/// A scratch directory beside the test binary: on the filesystem the build
/// uses (a real disk, unlike a tmpfs /tmp), wherever CARGO_TARGET_DIR puts it.
/// `CARGO_MANIFEST_DIR/../../target` exists only with the default target
/// directory, and both tests failed with NotFound under a shared one.
fn on_the_build_filesystem() -> tempfile::TempDir {
    let exe = std::env::current_exe().unwrap();
    tempfile::tempdir_in(exe.parent().unwrap()).unwrap()
}

/// A fresh root disk is No_COW where the filesystem has the flag (the build
/// directory on Btrfs); elsewhere the flag is refused and nothing fails.
#[test]
fn a_fresh_root_disk_is_marked_no_cow() {
    let dir = on_the_build_filesystem();
    let file = File::create(dir.path().join("disk")).unwrap();
    set_nocow(&file);
    let mut flags: libc::c_long = 0;
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) } != 0 {
        eprintln!("no inode flags here: {}", std::io::Error::last_os_error());
        return;
    }
    let btrfs = unsafe {
        let mut stat: libc::statfs = std::mem::zeroed();
        libc::fstatfs(file.as_raw_fd(), &mut stat) == 0 && stat.f_type == libc::BTRFS_SUPER_MAGIC
    };
    if btrfs {
        assert_ne!(flags & FS_NOCOW_FL, 0, "Btrfs took the flag");
    }
}

/// Merging a restored VM's dirtied pages onto the memory it was restored
/// from: reflinks only, the result byte-exact. Needs a filesystem with
/// reflinks (the build directory on Btrfs); skipped elsewhere.
#[test]
fn saved_memory_merges_by_reflink() {
    let dir = on_the_build_filesystem();
    let page = 4096;
    let base = dir.path().join("base");
    fs::write(&base, vec![b'a'; 16 * page]).unwrap();
    let dirty = dir.path().join("dirty");
    {
        let file = File::create(&dirty).unwrap();
        file.set_len(16 * page as u64).unwrap();
        use std::os::unix::fs::FileExt;
        file.write_all_at(&vec![b'b'; page], page as u64).unwrap();
        file.write_all_at(&vec![b'c'; 2 * page], 8 * page as u64)
            .unwrap();
        file.sync_all().unwrap();
    }
    let state_dir = open_directory(dir.path()).unwrap();
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let merged = dir.path().join("merged");
    match merge_memory_at(
        &state_dir,
        OsStr::new("base"),
        OsStr::new("dirty"),
        OsStr::new("merged"),
        uid,
        gid,
    ) {
        Err(error) if format!("{error:#}").contains("reflink the saved memory") => {
            eprintln!("no reflinks here: {error:#}");
            return;
        }
        result => {
            result.unwrap();
        }
    }
    let bytes = fs::read(&merged).unwrap();
    let mut expected = vec![b'a'; 16 * page];
    expected[page..2 * page].fill(b'b');
    expected[8 * page..10 * page].fill(b'c');
    assert!(bytes == expected, "merged memory differs");
    // Both inputs are untouched.
    assert_eq!(fs::read(&base).unwrap(), vec![b'a'; 16 * page]);
    assert!(
        merge_memory_at(
            &state_dir,
            OsStr::new("base"),
            OsStr::new("dirty"),
            OsStr::new("merged"),
            uid,
            gid,
        )
        .is_err(),
        "never overwrites"
    );
}

#[test]
fn stripped_set_id_modes_come_back_inside_the_image_only() {
    let commands = guest_mode_commands(&[
        ("/usr/bin/sudo".into(), 0o104755),
        ("/var/mail".into(), 0o042775),
        ("/odd name".into(), 0o104755),
        ("/quote\"d".into(), 0o104755),
        ("/plain".into(), 0o100755),
    ]);
    assert_eq!(
        commands,
        "set_inode_field /usr/bin/sudo mode 0104755\nset_inode_field /var/mail mode 042775\n"
    );
}

#[test]
fn saved_memory_rejects_symlinks_fifos_hardlinks_and_wrong_uid() {
    let dir = tempfile::tempdir().unwrap();
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let regular = dir.path().join("regular");
    fs::write(&regular, b"secret").unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&regular, &link).unwrap();
    let hard = dir.path().join("hard");
    fs::hard_link(&regular, &hard).unwrap();
    let fifo = dir.path().join("fifo");
    let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
    let state_dir = open_directory(dir.path()).unwrap();

    assert!(open_state_file(&state_dir, OsStr::new("link"), uid).is_err());
    assert!(open_state_file(&state_dir, OsStr::new("fifo"), uid).is_err());
    assert!(open_state_file(&state_dir, OsStr::new("hard"), uid).is_err());
    assert!(open_state_file(&state_dir, OsStr::new("regular"), uid).is_err()); // nlink == 2
    let err = merge_memory_at(
        &state_dir,
        OsStr::new("hard"),
        OsStr::new("regular"),
        OsStr::new("out-hard"),
        uid,
        gid,
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("unsafe saved state file hard"),
        "unexpected error: {err:#}"
    );
    assert!(!dir.path().join("out-hard").exists());

    fs::remove_file(&hard).unwrap();
    assert!(
        open_state_file(&state_dir, OsStr::new("regular"), uid)
            .unwrap()
            .is_some()
    );
    assert!(open_state_file(&state_dir, OsStr::new("regular"), uid + 1).is_err());

    for (base, dirty, out, expected_err) in [
        ("link", "regular", "out1", "open saved state link"),
        ("regular", "link", "out2", "open saved state link"),
        ("fifo", "regular", "out3", "unsafe saved state file fifo"),
        ("regular", "fifo", "out4", "unsafe saved state file fifo"),
    ] {
        let err = merge_memory_at(
            &state_dir,
            OsStr::new(base),
            OsStr::new(dirty),
            OsStr::new(out),
            uid,
            gid,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains(expected_err),
            "unexpected error for {out}: {err:#}"
        );
        assert!(!dir.path().join(out).exists(), "{out} must not be created");
    }

    let err = merge_memory_at(
        &state_dir,
        OsStr::new("regular"),
        OsStr::new("regular"),
        OsStr::new("out5"),
        uid + 1,
        gid,
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("unsafe saved state file regular"),
        "unexpected error for out5: {err:#}"
    );
    assert!(
        !dir.path().join("out5").exists(),
        "out5 must not be created"
    );

    let err = merge_memory_at(
        &state_dir,
        OsStr::new("regular"),
        OsStr::new("regular"),
        OsStr::new("link"),
        uid,
        gid,
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("create link"),
        "unexpected error for existing link output: {err:#}"
    );
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&regular).unwrap(), b"secret");
}

#[tokio::test]
async fn connect_unix_refuses_symlinks_and_non_sockets() {
    let dir = tempfile::tempdir().unwrap();
    let real_socket = dir.path().join("real.sock");
    let _listener = UnixListener::bind(&real_socket).unwrap();
    let link_socket = dir.path().join("link.sock");
    std::os::unix::fs::symlink(&real_socket, &link_socket).unwrap();
    let regular = dir.path().join("plain");
    fs::write(&regular, b"x").unwrap();

    assert!(api::connect_unix(&real_socket).await.is_ok());
    assert!(api::connect_unix(&link_socket).await.is_err());
    assert!(api::connect_unix(&regular).await.is_err());

    // Long path (> 100 bytes) also refuses symlinks.
    let deep = dir.path().join("x".repeat(60)).join("y".repeat(60));
    fs::create_dir_all(&deep).unwrap();
    let deep_link = deep.join("v.sock");
    std::os::unix::fs::symlink(&real_socket, &deep_link).unwrap();
    assert!(deep_link.as_os_str().len() > 108);
    assert!(api::connect_unix(&deep_link).await.is_err());
}
