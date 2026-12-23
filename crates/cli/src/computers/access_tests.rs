//! Offline: an in-memory sandbox host, no sshfs, FUSE, root or network.
use super::*;
use bruh_compute_sandbox::testing::{ID, fake, requested, running};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Whether no listener accepts on `address`, within a short bound.
///
/// Linux may complete a loopback connect to a closed ephemeral port by picking
/// that same port as the source (TCP self-connect); such a stream has equal
/// local and peer addresses and proves nothing about a listener. A sibling
/// test's child forked before its exec can also briefly hold the inherited
/// listener; that passes, a forward that kept listening does not.
async fn nothing_listens(address: &str) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match tokio::net::TcpStream::connect(address).await {
            Err(_) => return true,
            Ok(stream) if stream.local_addr().unwrap() == stream.peer_addr().unwrap() => {
                return true;
            }
            Ok(_) if tokio::time::Instant::now() >= deadline => return false,
            Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
        }
    }
}

#[tokio::test]
async fn forwards_carry_bytes_both_ways_and_hold_the_deletion_lease() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.yaml");
    let fake = fake();
    let host = running(&fake, requested()).await;
    let ports = Ports::default();
    let forward = ports
        .sandbox
        .forward("dev", &host, ID, &config, 8080, 0)
        .await
        .unwrap();
    assert_eq!(
        (forward.remote_port, forward.state.as_str()),
        (8080, "listening")
    );
    assert!(forward.local_address.starts_with("127.0.0.1:"));
    // Repeating the same forward returns it rather than opening another.
    let again = ports
        .sandbox
        .forward("dev", &host, ID, &config, 8080, 0)
        .await
        .unwrap();
    assert_eq!(again.local_port, forward.local_port);

    for round in 0..2 {
        let mut socket = tokio::net::TcpStream::connect(&forward.local_address)
            .await
            .unwrap();
        let payload: Vec<u8> = (0..200_000u32).map(|n| (n + round) as u8).collect();
        let (mut read, mut write) = socket.split();
        let send = async {
            write.write_all(&payload).await.unwrap();
            write.shutdown().await.unwrap();
        };
        let mut echoed = Vec::new();
        let receive = read.read_to_end(&mut echoed);
        let (_, received) = tokio::join!(send, receive);
        received.unwrap();
        assert_eq!(echoed, payload, "round {round}");
    }
    {
        let state = fake.state.lock().unwrap();
        // Leave loopback selection to the guest: pinning IPv4 here bypasses
        // its fallback for applications that listen only on ::1.
        assert_eq!(
            state.connects,
            [(String::new(), 8080), (String::new(), 8080)]
        );
        assert!(state.guest_headers.iter().all(|h| h == ID));
    }
    let entries = ports.entries().await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["endpoint"], host.config.endpoint);
    // Delete takes the access lease exclusively; an open forward refuses it.
    assert!(bruh_compute_docker::mount::lease(&config, ID).is_err());

    ports.unforward("dev", forward.local_port).await.unwrap();
    assert!(ports.entries().await.is_empty());
    assert!(nothing_listens(&forward.local_address).await);
    assert!(ports.unforward("dev", forward.local_port).await.is_err());
    drop(bruh_compute_docker::mount::lease(&config, ID).unwrap());
}

#[tokio::test]
async fn forwards_require_a_running_sandbox_and_close_with_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.yaml");
    let fake = fake();
    let host = running(&fake, requested()).await;
    let ports = Ports::default();
    let other = "00000000-0000-4000-8000-000000000009";
    assert!(
        ports
            .sandbox
            .forward("dev", &host, other, &config, 80, 0)
            .await
            .is_err()
    );
    assert!(
        ports
            .sandbox
            .forward("dev", &host, ID, &config, 0, 0)
            .await
            .is_err()
    );
    // A refused attempt leaves no lease behind.
    drop(bruh_compute_docker::mount::lease(&config, other).unwrap());
    let forward = ports
        .sandbox
        .forward("dev", &host, ID, &config, 3000, 0)
        .await
        .unwrap();
    ports.close().await;
    assert!(ports.entries().await.is_empty());
    assert!(nothing_listens(&forward.local_address).await);
    drop(bruh_compute_docker::mount::lease(&config, ID).unwrap());
}

#[test]
fn mounts_are_passive_contained_and_read_only_by_default() {
    let source = source(ID);
    let mountpoint = Path::new("/tmp/view");
    let args: Vec<String> =
        bruh_sandbox_api::mount::sshfs_args(&source, WORKSPACE, mountpoint, true)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
    assert_eq!(args[0], "-f");
    assert_eq!(args[1], "-o");
    let options: Vec<_> = args[2].split(',').collect();
    for option in [
        "passive",
        "contain_symlinks",
        "nodev",
        "nosuid",
        "noexec",
        "ro",
    ] {
        assert!(options.contains(&option), "{option} in {options:?}");
    }
    assert!(options.contains(&format!("fsname={source}").as_str()));
    assert_eq!(&args[3..], ["sandbox:/workspace", "/tmp/view"]);
    let writable = bruh_sandbox_api::mount::sshfs_args(&source, WORKSPACE, mountpoint, false);
    assert!(writable[2].to_str().unwrap().split(',').any(|o| o == "rw"));
    let command = sshfs_command(&source, mountpoint, true);
    assert_eq!(command.as_std().get_program(), "sshfs");
}

#[test]
fn only_our_own_sshfs_mount_is_recognised() {
    let info = "\
22 1 0:21 / / rw - ext4 /dev/sda1 rw
41 22 0:40 / /tmp/my\\040view rw,nosuid - fuse.sshfs bruh-sandbox-x rw
42 22 0:41 / /tmp/other rw - tmpfs tmpfs rw
";
    let mounted =
        bruh_sandbox_api::mount::parse_mountinfo(info, Path::new("/tmp/my view")).unwrap();
    assert_eq!(
        (mounted.id, mounted.kind.as_str(), mounted.source.as_str()),
        (41, "fuse.sshfs", "bruh-sandbox-x")
    );
    assert!(bruh_sandbox_api::mount::parse_mountinfo(info, Path::new("/tmp/absent")).is_none());
}

#[tokio::test]
async fn mountpoints_must_be_safe_controller_directories() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.yaml");
    let fake = fake();
    let host = running(&fake, requested()).await;
    let mounts = Mounts::default();
    std::fs::create_dir(dir.path().join("full")).unwrap();
    std::fs::write(dir.path().join("full/file"), b"").unwrap();
    std::os::unix::fs::symlink(dir.path().join("full"), dir.path().join("link")).unwrap();
    for bad in [
        Path::new("relative"),
        &dir.path().join("full"),
        &dir.path().join("link"),
    ] {
        assert!(
            mounts
                .sandbox
                .mount("dev", &host, ID, &config, bad, true)
                .await
                .is_err(),
            "{bad:?}"
        );
    }
    // Refusals hold no lease and record nothing.
    assert!(mounts.entries().await.is_empty());
    drop(bruh_compute_docker::mount::lease(&config, ID).unwrap());
    assert!(mounts.unmount("dev").await.is_err());
}

/// Against a real host: BRUH_SANDBOX_LIVE_HOST=/run/bruh-sandbox/hostd.sock (or
/// ssh://user@host) cargo test -p bruh-cli live_forward_and_mount -- --ignored.
/// Needs an image with python3 and sftp-server (default
/// docker-daemon:bruh-sandbox:dev) and controller sshfs/FUSE.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a running sandbox host, sshfs and FUSE"]
async fn live_forward_and_mount() {
    use bruh_compute::Provider;
    let endpoint = std::env::var("BRUH_SANDBOX_LIVE_HOST").expect("set BRUH_SANDBOX_LIVE_HOST");
    let image = std::env::var("BRUH_SANDBOX_LIVE_IMAGE")
        .unwrap_or_else(|_| "docker-daemon:bruh-sandbox:dev".into());
    let requested: bruh_compute_sandbox::Config = serde_json::from_value(serde_json::json!({
        "endpoint": endpoint, "image": image,
        "remote_command": std::env::var("BRUH_SANDBOX_LIVE_REMOTE_COMMAND").ok(),
    }))
    .unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let frozen = SandboxHost::new("live".into(), requested)
        .unwrap()
        .prepare(&id, &format!("live-{id}"))
        .await
        .unwrap();
    let host = SandboxHost::new("live".into(), frozen).unwrap();
    host.create(&id).await.unwrap();
    let result = async {
        let computer = host.connect(&id).await?;
        let sh = |command: &str| bruh_core::computer::ExecRequest {
            command: command.into(),
            cwd: "/workspace".into(),
            timeout: Duration::from_secs(30),
        };
        computer
            .write(
                Path::new("/workspace/hello.txt"),
                b"hello from the sandbox\n",
            )
            .await?;
        computer
            .exec(sh(
                "setsid -f python3 -m http.server 8765 --bind 127.0.0.1 >/dev/null 2>&1; sleep 1",
            ))
            .await?;
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.yaml");

        let ports = Ports::default();
        let forward = ports
            .sandbox
            .forward("live", &host, &id, &config, 8765, 0)
            .await?;
        let mut socket = tokio::net::TcpStream::connect(&forward.local_address).await?;
        socket
            .write_all(b"GET /hello.txt HTTP/1.0\r\nHost: x\r\n\r\n")
            .await?;
        let mut response = Vec::new();
        socket.read_to_end(&mut response).await?;
        let response = String::from_utf8_lossy(&response).into_owned();
        anyhow::ensure!(response.contains("hello from the sandbox"), "{response}");
        ports.unforward("live", forward.local_port).await?;

        let mounts = Mounts::default();
        let view = dir.path().join("view");
        let mounted = mounts
            .sandbox
            .mount("live", &host, &id, &config, &view, true)
            .await?;
        anyhow::ensure!(mounted.state == "mounted", "{mounted:?}");
        let read = tokio::fs::read(view.join("hello.txt")).await?;
        anyhow::ensure!(read == b"hello from the sandbox\n");
        anyhow::ensure!(
            tokio::fs::write(view.join("nope.txt"), b"x").await.is_err(),
            "read-only mount accepted a write"
        );
        anyhow::ensure!(bruh_compute_docker::mount::lease(&config, &id).is_err());
        mounts.unmount("live").await?;
        anyhow::ensure!(mounted_at(&view).is_none());
        let rw = mounts
            .sandbox
            .mount("live", &host, &id, &config, &view, false)
            .await?;
        tokio::fs::write(view.join("from-controller.txt"), b"written\n").await?;
        anyhow::ensure!(
            computer
                .read(Path::new("/workspace/from-controller.txt"))
                .await?
                == b"written\n"
        );
        drop(rw);
        anyhow::ensure!(mounts.close().await.is_empty());
        Ok::<_, anyhow::Error>(())
    }
    .await;
    host.delete(&id).await.unwrap();
    result.unwrap();
}
fn mounted_at(path: &Path) -> Option<bruh_sandbox_api::mount::Mounted> {
    mounted(path).unwrap()
}

/// A mount record whose bridge is `task`, as `mount` leaves it, at `mountpoint`.
/// Used by the mount tests, which are Linux-only.
#[cfg(target_os = "linux")]
async fn record(
    mounts: &SandboxMounts,
    config: &Path,
    mountpoint: &Path,
    task: JoinHandle<Result<()>>,
) {
    let entry = MountEntry {
        computer: "dev".into(),
        request_id: ID.into(),
        endpoint: requested().endpoint,
        mountpoint: mountpoint.into(),
        read_only: true,
        state: "starting".into(),
        error: None,
    };
    mounts.mounts.lock().await.insert(
        "dev".into(),
        Mount {
            entry,
            spec: requested(),
            source: source(ID),
            mount_id: None,
            task: Some(task),
            _lease: shared_lease(config, ID).unwrap(),
            _slot: mount_slot(config, ID).unwrap(),
        },
    );
}

// Workspace mounts (SSHFS/FUSE, /proc/self/mountinfo) are Linux-only.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn unmounting_a_failed_mount_releases_it_instead_of_panicking() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.yaml");
    let mounts = SandboxMounts::default();
    let task = tokio::spawn(async { Err(anyhow::anyhow!("no SFTP server in the image")) });
    record(&mounts, &config, &dir.path().join("view"), task).await;
    // What mount() does when the bridge ends before the mount appears.
    {
        let mut guard = mounts.mounts.lock().await;
        let mount = guard.get_mut("dev").unwrap();
        while !mount.finished() {
            tokio::task::yield_now().await;
        }
        assert!(mount.failure().await.unwrap().contains("no SFTP server"));
        assert!(mount.failure().await.is_none(), "the outcome is taken once");
    }
    assert_eq!(mounts.entries().await[0].state, "disconnected");
    mounts.unmount("dev").await.unwrap();
    assert!(mounts.entries().await.is_empty());
    // Both leases are gone: delete and a new mount can proceed.
    drop(bruh_compute_docker::mount::lease(&config, ID).unwrap());
    drop(mount_slot(&config, ID).unwrap());
    assert!(mounts.close().await.is_empty());
}

// Workspace mounts (SSHFS/FUSE, /proc/self/mountinfo) are Linux-only.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn unmounting_a_starting_mount_stops_sshfs_before_releasing_its_leases() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.yaml");
    let mounts = SandboxMounts::default();
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    struct Flag(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let flag = Flag(stopped.clone());
    // A bridge still starting, as after a readiness timeout.
    let task = tokio::spawn(async move {
        let _flag = flag;
        std::future::pending::<Result<()>>().await
    });
    record(&mounts, &config, &dir.path().join("view"), task).await;
    let started = std::time::Instant::now();
    mounts.unmount("dev").await.unwrap();
    assert!(
        stopped.load(std::sync::atomic::Ordering::SeqCst),
        "sshfs must be gone before the record and leases are"
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "no wait for a mount that cannot appear"
    );
    drop(bruh_compute_docker::mount::lease(&config, ID).unwrap());
}

#[tokio::test]
async fn mount_diagnostics_are_bounded_as_they_arrive() {
    let mut capped = Capped::default();
    for _ in 0..100 {
        capped.write_all(&[b'x'; 4096]).await.unwrap();
    }
    assert_eq!(capped.bytes.len(), Capped::LIMIT);
}

// Workspace mounts (SSHFS/FUSE, /proc/self/mountinfo) are Linux-only.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn unmount_with_a_mountpoint_must_name_the_computers_mount() {
    let dir = tempfile::tempdir().unwrap();
    let tool = crate::computers::sandbox_host_tests::tool(dir.path());
    let view = dir.path().join("view");
    let task = tokio::spawn(std::future::pending::<Result<()>>());
    record(&tool.mounts.sandbox, &tool.path, &view, task).await;
    let error = tool
        .execute(serde_json::json!({"action":"unmount","computer":"dev","mountpoint":dir.path().join("elsewhere")}))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("is mounted at"), "{error:#}");
    assert_eq!(
        tool.mounts.entries().await.len(),
        1,
        "a refused unmount keeps the mount"
    );
    let done = tool
        .execute(serde_json::json!({"action":"unmount","computer":"dev","mountpoint":view}))
        .await
        .unwrap();
    assert_eq!(done["unmounted"], true);
    assert!(tool.mounts.entries().await.is_empty());
}
