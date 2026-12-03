use super::*;
use bruh_sandbox_api::pb;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use tokio::net::UnixListener;

#[tokio::test]
async fn shutdown_waits_for_cleanup_and_removes_the_private_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("guest.sock");
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_until(socket.clone(), async {
        let _ = stopped.await;
    }));
    tokio::time::timeout(Duration::from_secs(3), async {
        while !socket.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let client = bruh_sandbox_api::client::Channel::guest(&socket).guest_service();
    let mut exec = client.exec().await.unwrap();
    exec.send(pb::ExecRequest {
        input: Some(pb::__buffa::oneof::exec_request::Input::Start(Box::new(
            pb::ProcessSpec {
                shell: "echo $$; exec sleep 60".into(),
                working_directory: "/".into(),
                ..Default::default()
            },
        ))),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut pid = 0;
    while pid == 0 {
        let event = exec.message().await.unwrap().unwrap().to_owned_message();
        if let Some(pb::__buffa::oneof::process_event::Event::Started(started)) =
            event.event.into_option().unwrap().event
        {
            pid = started.pid;
        }
    }
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map_or(true, |stat| stat.contains(") Z ")),
        "shutdown left the process running"
    );
    assert!(!socket.exists());
}

#[tokio::test]
async fn a_live_peer_socket_is_not_unlinked() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("guest.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    assert!(
        serve_until(socket.clone(), std::future::pending())
            .await
            .is_err()
    );
    assert!(socket.exists());
}

#[test]
fn serve_http_credentials_are_removed_from_environment() {
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, "file-token-with-at-least-32-bytes\n").unwrap();
    for mode in ["env", "file"] {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "tests::http_credentials_helper", "--nocapture"])
            .env("BRUH_TEST_HTTP_CREDS_MODE", mode)
            .env("BRUH_SANDBOX_ACTOR_UID_FILE", "/run/ate-identity/uid");
        if mode == "env" {
            command
                .env("BRUH_SANDBOX_TOKEN", "env-token-with-at-least-32-bytes")
                .env_remove("BRUH_SANDBOX_TOKEN_FILE");
        } else {
            command
                .env("BRUH_SANDBOX_TOKEN_FILE", &token_file)
                .env_remove("BRUH_SANDBOX_TOKEN");
        }
        assert!(command.status().unwrap().success());
    }
}

#[test]
fn http_credentials_helper() {
    let Some(mode) = std::env::var_os("BRUH_TEST_HTTP_CREDS_MODE") else {
        return;
    };
    let environ_path = format!("/proc/{}/environ", std::process::id());
    let readable_before = std::process::Command::new("cat")
        .arg(&environ_path)
        .output()
        .unwrap();
    assert!(
        readable_before.status.success(),
        "expected /proc/self-parent/environ to be readable before disabling dumpability"
    );
    let (token, identity) = read_http_credentials().unwrap();
    if mode == "env" {
        assert_eq!(token, "env-token-with-at-least-32-bytes");
    } else {
        assert_eq!(token, "file-token-with-at-least-32-bytes");
    }
    assert_eq!(identity, Some(PathBuf::from("/run/ate-identity/uid")));
    assert_eq!(std::env::var_os("BRUH_SANDBOX_TOKEN"), None);
    assert_eq!(std::env::var_os("BRUH_SANDBOX_TOKEN_FILE"), None);
    assert_eq!(std::env::var_os("BRUH_SANDBOX_ACTOR_UID_FILE"), None);
    assert_eq!(
        unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) },
        0,
        "process must be non-dumpable after reading HTTP credentials"
    );
    let readable_after = std::process::Command::new("cat")
        .arg(&environ_path)
        .output()
        .unwrap();
    assert!(
        !readable_after.status.success(),
        "same-UID child should not be able to read /proc/<pid>/environ after PR_SET_DUMPABLE=0"
    );
}
