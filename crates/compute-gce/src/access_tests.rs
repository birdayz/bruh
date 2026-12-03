//! Offline: the fake GCE, and fake ssh/sshfs scripts run by sh. No FUSE,
//! sshd or network.
use super::*;
use crate::tests::{config, provider};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};

const ID: &str = "0f8c2c3e-6d1a-4a7b-9c55-1d2e3f4a5b6c";

struct Flag(Arc<AtomicBool>);
impl Drop for Flag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}
fn guard() -> (Arc<AtomicBool>, impl FnOnce() -> Result<Guard>) {
    let released = Arc::new(AtomicBool::new(false));
    let flag = Flag(released.clone());
    (released, move || Ok(Box::new(flag) as Guard))
}
fn unleased() -> Result<Guard> {
    bail!("an existing record must not take new leases")
}

async fn running(dir: &Path, iap: bool) -> Gce {
    let mut config = config(dir);
    config.iap = iap;
    let (fake, gce) = provider(dir, config);
    bruh_compute::Provider::create(&gce, ID).await.unwrap();
    let name = gce.instance_name(ID).unwrap();
    fake.state.lock().unwrap().host_keys.insert(
        name,
        json!([{"namespace": "hostkeys", "key": "ssh-ed25519", "value": "AAAAC3NzaC1lZDI1NTE5AAAAIHost"}]),
    );
    gce
}
fn deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_secs(5)
}
fn script(dir: &Path, name: &str, body: &str) -> Vec<OsString> {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    vec!["sh".into(), path.into()]
}

#[tokio::test]
async fn mounts_and_forwards_use_the_pinned_connect_options_direct_and_through_iap() {
    let dir = tempfile::tempdir().unwrap();
    let gce = running(dir.path(), false).await;
    let name = gce.instance_name(ID).unwrap();
    let ssh = gce.ssh(ID, deadline()).await.unwrap();
    let known_hosts = gce.known_hosts(&name);
    assert_eq!(
        std::fs::read_to_string(&known_hosts).unwrap(),
        format!("{name} ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHost\n")
    );
    assert_eq!(ssh.options, gce.ssh_options(&name, &known_hosts));
    assert!(
        ssh.options
            .contains(&"StrictHostKeyChecking=yes".to_string())
    );
    assert!(ssh.options.contains(&format!("HostKeyAlias={name}")));
    assert_eq!(ssh.target, "bruh@203.0.113.7");
    assert!(ssh.token.is_none());

    let mut prefix = vec!["-T".to_string()];
    prefix.extend(ssh.options.iter().cloned());
    let sftp = sftp_args(&ssh, WORKSPACE, true);
    assert_eq!(sftp[..prefix.len()], prefix[..]);
    assert_eq!(sftp[prefix.len()], "bruh@203.0.113.7");
    assert_eq!(
        sftp.len(),
        prefix.len() + 2,
        "the SFTP server is one remote command"
    );
    let server = &sftp[prefix.len() + 1];
    assert!(
        server.contains("exec /usr/lib/openssh/sftp-server -d '/workspace' -R;"),
        "{server}"
    );
    assert!(
        !sftp_args(&ssh, WORKSPACE, false)
            .last()
            .unwrap()
            .contains(" -R")
    );

    let forward = forward_args(&ssh, 5000, 8080);
    assert_eq!(forward[..prefix.len()], prefix[..]);
    assert_eq!(
        forward[prefix.len()..],
        [
            "-N",
            "-o",
            "ExitOnForwardFailure=yes",
            "-L",
            "127.0.0.1:5000:localhost:8080",
            "bruh@203.0.113.7"
        ]
    );

    let dir = tempfile::tempdir().unwrap();
    let iap = running(dir.path(), true).await;
    let ssh = iap.ssh(ID, deadline()).await.unwrap();
    assert_eq!(ssh.target, format!("bruh@{name}"));
    assert!(ssh.options.iter().any(|o| o.starts_with(&format!(
        "ProxyCommand=gcloud compute start-iap-tunnel {name} 22 --listen-on-stdin"
    ))));
    let command = ssh.command(&["ssh".into()], &forward_args(&ssh, 5000, 8080));
    let env: Vec<_> = command.as_std().get_envs().collect();
    assert_eq!(
        env,
        [(
            std::ffi::OsStr::new("CLOUDSDK_AUTH_ACCESS_TOKEN"),
            Some(std::ffi::OsStr::new("fake-token"))
        )]
    );
    assert_eq!(command.as_std().get_program(), "ssh");
}

#[tokio::test]
async fn access_refuses_a_vm_that_is_not_running() {
    let dir = tempfile::tempdir().unwrap();
    let gce = running(dir.path(), false).await;
    let context = bruh_compute::MutationContext {
        operation_id: uuid::Uuid::new_v4().to_string(),
        expected_revision: None,
    };
    bruh_compute::Provider::suspend_filesystem(&gce, ID, &context)
        .await
        .unwrap();
    let forwards = Forwards::default();
    let (released, leases) = guard();
    let error = forwards
        .forward("dev", &gce, ID, 8080, 0, leases)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("terminated; connect does not start it"),
        "{error:#}"
    );
    assert!(released.load(Ordering::SeqCst));
    assert!(forwards.entries().await.is_empty());
    let error = forwards
        .forward("dev", &gce, ID, 0, 0, unleased)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("remote_port"));
}

const LISTEN: &str = r#"while [ $# -gt 0 ]; do [ "$1" = -L ] && spec=$2; shift; done
port=${spec#127.0.0.1:}; port=${port%%:*}
exec python3 -c 'import socket, sys, time
s = socket.socket(); s.bind(("127.0.0.1", int(sys.argv[1]))); s.listen(); time.sleep(600)' "$port"
"#;

#[tokio::test]
async fn forwards_listen_before_returning_and_release_their_lease_on_unforward() {
    let dir = tempfile::tempdir().unwrap();
    let gce = running(dir.path(), false).await;
    let forwards = Forwards {
        forwards: Default::default(),
        ssh: script(dir.path(), "ssh", LISTEN),
    };
    let (released, leases) = guard();
    let entry = forwards
        .forward("dev", &gce, ID, 8080, 0, leases)
        .await
        .unwrap();
    assert_eq!(entry.state, "listening");
    assert_ne!(entry.local_port, 0);
    assert_eq!(
        entry.local_address,
        format!("127.0.0.1:{}", entry.local_port)
    );
    assert_eq!(entry.instance, gce.instance_name(ID).unwrap());
    assert!(listening(entry.local_port));
    let again = forwards
        .forward("dev", &gce, ID, 8080, 0, unleased)
        .await
        .unwrap();
    assert_eq!(again.local_port, entry.local_port);
    let mut other = gce.clone();
    other.config.zone = "us-central1-b".into();
    let error = forwards
        .forward("dev", &other, ID, 9090, 0, unleased)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("different sandbox generation"));
    assert!(forwards.owns("dev", entry.local_port).await);
    assert_eq!(forwards.entries().await.len(), 1);
    assert!(!released.load(Ordering::SeqCst));

    let (released_busy, leases) = guard();
    let error = forwards
        .forward("dev", &gce, ID, 9090, entry.local_port, leases)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("bind controller loopback port"),
        "{error:#}"
    );
    assert!(released_busy.load(Ordering::SeqCst));

    forwards.unforward("dev", entry.local_port).await.unwrap();
    assert!(released.load(Ordering::SeqCst));
    assert!(forwards.entries().await.is_empty());
    assert!(
        !listening(entry.local_port),
        "the ssh process group is gone"
    );
    assert!(forwards.unforward("dev", entry.local_port).await.is_err());

    let (released, leases) = guard();
    forwards
        .forward("dev", &gce, ID, 8080, 0, leases)
        .await
        .unwrap();
    forwards.close().await;
    assert!(released.load(Ordering::SeqCst));
    assert!(forwards.entries().await.is_empty());
}

#[tokio::test]
async fn a_forward_whose_ssh_exits_fails_with_its_stderr_and_keeps_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let gce = running(dir.path(), false).await;
    let ssh = script(
        dir.path(),
        "ssh",
        "echo 'bind [127.0.0.1]:1: Address already in use' >&2\nexit 255\n",
    );
    let forwards = Forwards {
        forwards: Default::default(),
        ssh,
    };
    let (released, leases) = guard();
    let error = forwards
        .forward("dev", &gce, ID, 8080, 0, leases)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("Address already in use"),
        "{error:#}"
    );
    assert!(released.load(Ordering::SeqCst));
    assert!(forwards.entries().await.is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_mount_whose_sshfs_fails_is_retained_until_unmounted() {
    let dir = tempfile::tempdir().unwrap();
    let gce = running(dir.path(), false).await;
    let sshfs = script(
        dir.path(),
        "sshfs",
        "[ \"$1\" = --help ] && { echo '-o contain_symlinks'; exit 0; }\necho 'read: Connection reset by peer' >&2\nexit 1\n",
    );
    let mounts = Mounts {
        mounts: Default::default(),
        ssh: script(dir.path(), "ssh", "exec sleep 600\n"),
        sshfs,
    };
    let view = dir.path().join("view");
    let (released, leases) = guard();
    let error = mounts
        .mount("dev", &gce, ID, &view, true, leases)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("Connection reset by peer"),
        "{error:#}"
    );
    assert!(
        !released.load(Ordering::SeqCst),
        "a failed mount keeps its record and leases"
    );
    let entries = mounts.entries().await;
    assert_eq!(entries[0].state, "disconnected");
    assert!(entries[0].read_only);
    let error = mounts
        .mount("dev", &gce, ID, &view, false, unleased)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("changing mountpoint or access"));
    let error = mounts
        .mount("dev", &gce, ID, &view, true, unleased)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("unmount before retrying"));
    assert!(mounts.owns("dev").await);
    mounts.unmount("dev").await.unwrap();
    assert!(released.load(Ordering::SeqCst));
    assert!(mounts.entries().await.is_empty());
    assert!(mounts.unmount("dev").await.is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn mounts_refuse_unsafe_mountpoints_and_sshfs_without_contained_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let gce = running(dir.path(), false).await;
    let mounts = Mounts {
        mounts: Default::default(),
        ssh: script(dir.path(), "ssh", "exec sleep 600\n"),
        sshfs: script(dir.path(), "sshfs", "echo 'usage: sshfs'\n"),
    };
    let full = dir.path().join("full");
    std::fs::create_dir(&full).unwrap();
    std::fs::set_permissions(&full, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    std::fs::write(full.join("keep"), "data").unwrap();
    let (released, leases) = guard();
    let error = mounts
        .mount("dev", &gce, ID, &full, true, leases)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("must be empty"), "{error:#}");
    assert!(released.load(Ordering::SeqCst));
    let (released, leases) = guard();
    let error = mounts
        .mount("dev", &gce, ID, &dir.path().join("view"), true, leases)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("contain_symlinks"), "{error:#}");
    assert!(released.load(Ordering::SeqCst));
    assert!(mounts.entries().await.is_empty());
}

#[tokio::test]
async fn ssh_config_writes_the_connect_options_without_a_token() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let gce = running(dir.path(), false).await;
    let name = gce.instance_name(ID).unwrap();
    let error = gce.ssh_config(ID, "bad alias", &[]).await.unwrap_err();
    assert!(error.to_string().contains("alias"), "{error:#}");
    let access = gce
        .ssh_config(ID, "bruh-dev", &["/opt/bruh".into()])
        .await
        .unwrap();
    let file = gce.ssh_config_file(&name);
    assert_eq!(access.config_file, file);
    assert_eq!(access.host, "bruh-dev");
    assert_eq!(access.ssh, format!("ssh -F {} bruh-dev", file.display()));
    assert_eq!(access.git_ssh_command, format!("ssh -F {}", file.display()));
    assert_eq!(access.rsync_rsh, access.git_ssh_command);
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let key = gce.config.ssh_private_key_file.display();
    let known_hosts = gce.known_hosts(&name);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!(
            "Host bruh-dev\n  HostName 203.0.113.7\n  User bruh\n  IdentityFile {key}\n  IdentitiesOnly yes\n  BatchMode yes\n  \
             StrictHostKeyChecking yes\n  UserKnownHostsFile {}\n  HostKeyAlias {name}\n  ServerAliveInterval 10\n  ConnectTimeout 20\n",
            known_hosts.display()
        )
    );
    assert!(
        std::fs::read_to_string(&known_hosts)
            .unwrap()
            .starts_with(&format!("{name} ssh-ed25519 "))
    );

    let dir = tempfile::tempdir().unwrap();
    let iap = running(dir.path(), true).await;
    let proxy = [
        "/opt/my bruh/bruh",
        "compute",
        "iap-proxy",
        "--config",
        "/home/me/.bruh/config.yaml",
        "--provider",
        "cloud",
    ]
    .map(String::from);
    let access = iap.ssh_config(ID, "bruh-dev", &proxy).await.unwrap();
    let text = std::fs::read_to_string(&access.config_file).unwrap();
    assert!(text.contains(&format!("  HostName {name}\n")), "{text}");
    assert!(
        text.contains(&format!(
            "  ProxyCommand '/opt/my bruh/bruh' compute iap-proxy --config /home/me/.bruh/config.yaml --provider cloud \
             --instance {name} --zone us-central1-a --project p\n"
        )),
        "{text}"
    );
    assert!(
        !text.contains("fake-token") && !text.contains("gcloud"),
        "{text}"
    );

    let mut gcloud = iap.clone();
    gcloud.config.credentials = crate::Credentials::Gcloud;
    let text = std::fs::read_to_string(
        gcloud
            .ssh_config(ID, "bruh-dev", &proxy)
            .await
            .unwrap()
            .config_file,
    )
    .unwrap();
    assert!(
        text.contains(&format!(
            "  ProxyCommand gcloud compute start-iap-tunnel {name} 22 --listen-on-stdin "
        )),
        "{text}"
    );

    bruh_compute::Provider::delete(&iap, ID).await.unwrap();
    assert!(!access.config_file.exists());
}

#[tokio::test]
async fn ssh_config_refuses_a_vm_that_is_not_running() {
    let dir = tempfile::tempdir().unwrap();
    let gce = running(dir.path(), true).await;
    let context = bruh_compute::MutationContext {
        operation_id: uuid::Uuid::new_v4().to_string(),
        expected_revision: None,
    };
    bruh_compute::Provider::suspend_filesystem(&gce, ID, &context)
        .await
        .unwrap();
    let error = gce.ssh_config(ID, "bruh-dev", &[]).await.unwrap_err();
    assert!(format!("{error:#}").contains("terminated"), "{error:#}");
    assert!(
        !gce.ssh_config_file(&gce.instance_name(ID).unwrap())
            .exists()
    );
}

#[tokio::test]
async fn iap_proxy_runs_gcloud_with_the_provider_token() {
    let dir = tempfile::tempdir().unwrap();
    let gce = running(dir.path(), true).await;
    let command = gce
        .iap_proxy("bruh-abc-x", "europe-west1-b", "my-project")
        .await
        .unwrap();
    assert_eq!(command.get_program(), "gcloud");
    let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(
        args,
        [
            "compute",
            "start-iap-tunnel",
            "bruh-abc-x",
            "22",
            "--listen-on-stdin",
            "--zone",
            "europe-west1-b",
            "--project",
            "my-project",
            "--verbosity=warning"
        ]
    );
    let env: Vec<_> = command.get_envs().collect();
    assert_eq!(
        env,
        [(
            std::ffi::OsStr::new("CLOUDSDK_AUTH_ACCESS_TOKEN"),
            Some(std::ffi::OsStr::new("fake-token"))
        )]
    );
    for (instance, zone, project) in [("x;rm", "z", "p"), ("x", "", "p"), ("x", "z", "P q")] {
        assert!(gce.iap_proxy(instance, zone, project).await.is_err());
    }
    let mut gcloud = gce.clone();
    gcloud.config.credentials = crate::Credentials::Gcloud;
    assert_eq!(
        gcloud
            .iap_proxy("x", "z", "p")
            .await
            .unwrap()
            .get_envs()
            .count(),
        0
    );
}
