//! The installed binary: `Hold` waits for process-group cleanup, SIGTERM
//! kills running work and removes the socket, and bad command lines start
//! nothing. No network, root, or runtime namespace.
//! The daemon binary runs only in a Linux guest (docs/specs/platforms.md).
#![cfg(target_os = "linux")]
use bruh_sandbox_api::{
    client::Channel,
    pb::{
        self,
        __buffa::oneof::{exec_request::Input, process_event::Event},
    },
    service::GuestServiceClient,
};
use connectrpc::ErrorCode;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command};

const FIRST: &str = "00000000-0000-0000-0000-000000000001";

struct Daemon {
    child: tokio::process::Child,
    _dir: tempfile::TempDir,
    socket: PathBuf,
    client: GuestServiceClient<bruh_sandbox_api::client::Transport>,
    /// What the daemon wrote to stderr so far.
    stderr: Arc<Mutex<Vec<u8>>>,
}
impl Daemon {
    async fn start() -> Self {
        Self::start_with_files(None).await
    }
    /// With `files`, the daemon's RLIMIT_NOFILE.
    async fn start_with_files(files: Option<u64>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("guest.sock");
        let mut command = Command::new(env!("CARGO_BIN_EXE_bruh-sandbox-guestd"));
        command
            .arg("serve")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(files) = files {
            unsafe {
                command.pre_exec(move || {
                    let limit = libc::rlimit {
                        rlim_cur: files,
                        rlim_max: files,
                    };
                    if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child = command.spawn().unwrap();
        let stderr = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn({
            let mut pipe = child.stderr.take().unwrap();
            let stderr = stderr.clone();
            async move {
                let mut buf = [0; 4096];
                while let Ok(n @ 1..) = pipe.read(&mut buf).await {
                    stderr.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !socket.exists() {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "daemon exited before readiness"
                );
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        let client = Channel::guest(&socket).guest_service();
        Self {
            child,
            _dir: dir,
            socket,
            client,
            stderr,
        }
    }
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr.lock().unwrap()).into_owned()
    }
    async fn hold(&self) -> Result<(), ErrorCode> {
        self.client
            .hold(pb::HoldRequest {
                token: FIRST.into(),
                ..Default::default()
            })
            .await
            .map(drop)
            .map_err(|e| e.code)
    }
    async fn release(&self) {
        self.client
            .release(pb::ReleaseRequest {
                token: FIRST.into(),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    async fn hold_when_drained(&self) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match self.hold().await {
                    Ok(()) => break,
                    Err(code) => assert_eq!(code, ErrorCode::Unavailable),
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("daemon never acknowledged drain");
    }
    async fn stop(mut self) {
        unsafe {
            libc::kill(self.child.id().unwrap() as i32, libc::SIGTERM);
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(3), self.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(!self.socket.exists());
    }
}

fn process_state(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .map(|stat| {
            stat.rsplit_once(')')
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap()
                .to_owned()
        })
}
fn assert_group_drained(leader: u32, descendant: u32) {
    assert_eq!(
        process_state(leader),
        None,
        "daemon did not reap its command leader"
    );
    assert!(
        process_state(descendant).is_none_or(|state| state == "Z" || state == "X"),
        "command descendant can still execute after drain ack"
    );
}

/// Starts a leader with a background descendant in its group on an open
/// Exec stream; evaluates to both PIDs.
macro_rules! command_group {
    ($stream:expr, $timeout_ms:expr) => {{
        $stream
            .send(pb::ExecRequest {
                input: Some(Input::Start(Box::new(pb::ProcessSpec {
                    shell: "echo $$; sleep 60 </dev/null >/dev/null 2>&1 & echo $!; wait".into(),
                    working_directory: "/".into(),
                    timeout_ms: $timeout_ms,
                    ..Default::default()
                }))),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut output = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            while output.iter().filter(|b| **b == b'\n').count() < 2 {
                let event = $stream.message().await.unwrap().unwrap().to_owned_message();
                if let Some(Event::Stdout(data)) = event.event.into_option().unwrap().event {
                    output.extend(data);
                }
            }
        })
        .await
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        let mut pids = output.lines().map(|line| line.parse::<u32>().unwrap());
        (pids.next().unwrap(), pids.next().unwrap())
    }};
}

#[tokio::test]
async fn cancel_and_deadline_drain_the_process_group_before_hold() {
    let daemon = Daemon::start().await;
    for cancel in [true, false] {
        let mut stream = daemon.client.exec().await.unwrap();
        let (leader, descendant) = command_group!(stream, if cancel { 60_000 } else { 500 });
        assert_eq!(daemon.hold().await, Err(ErrorCode::Unavailable));
        if cancel {
            drop(stream);
        } else {
            let mut timed_out = false;
            while let Some(message) = stream.message().await.unwrap() {
                if let Some(Event::Exited(exited)) = message
                    .to_owned_message()
                    .event
                    .into_option()
                    .unwrap()
                    .event
                {
                    timed_out = exited.timed_out;
                }
            }
            assert!(timed_out);
            // `exited` follows cleanup: the guest is already drained.
            assert_group_drained(leader, descendant);
        }
        daemon.hold_when_drained().await;
        assert_group_drained(leader, descendant);
        daemon.release().await;
    }
    daemon.stop().await;
}

#[tokio::test]
async fn losing_the_connection_drains_the_process_group_before_hold() {
    let daemon = Daemon::start().await;
    // A connection whose socket the test keeps a descriptor of, to break the
    // transport under a stream that stays open: no RST_STREAM, the bytes just
    // stop, as when hostd or the connect bridge dies.
    let transport = Arc::new(Mutex::new(None::<std::os::unix::net::UnixStream>));
    let channel = Channel::with_connector(tower::service_fn({
        let socket = daemon.socket.clone();
        let transport = transport.clone();
        move |_: http::Uri| {
            let socket = socket.clone();
            let transport = transport.clone();
            async move {
                let stream = std::os::unix::net::UnixStream::connect(&socket)?;
                *transport.lock().unwrap() = Some(stream.try_clone()?);
                stream.set_nonblocking(true)?;
                let stream = tokio::net::UnixStream::from_std(stream)?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        }
    }));
    let client = channel.guest_service();
    let mut stream = client.exec().await.unwrap();
    let (leader, descendant) = command_group!(stream, 60_000);
    assert_eq!(daemon.hold().await, Err(ErrorCode::Unavailable));
    transport
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    daemon.hold_when_drained().await;
    assert_group_drained(leader, descendant);
    daemon.release().await;
    drop((stream, client, channel));
    daemon.stop().await;
}

#[tokio::test]
async fn running_out_of_descriptors_refuses_connections_but_keeps_serving() {
    let mut daemon = Daemon::start_with_files(Some(40)).await;
    let mut stream = daemon.client.exec().await.unwrap();
    let (leader, _descendant) = command_group!(stream, 60_000);
    // Far more connections than descriptors: accept fails with EMFILE.
    let mut flood = Vec::new();
    for _ in 0..120 {
        if let Ok(connection) = tokio::net::UnixStream::connect(&daemon.socket).await {
            flood.push(connection);
        }
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while !daemon.stderr().contains("accept:") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("accept never failed");
    // The connection opened before the flood is still served.
    daemon
        .client
        .get_guest(pb::GetGuestRequest::default())
        .await
        .unwrap();
    drop(flood);
    // Accept is retried: once descriptors are free, a new connection is
    // served.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let fresh = Channel::guest(&daemon.socket).guest_service();
            let call = fresh.get_guest(pb::GetGuestRequest::default());
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(1), call).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no new connection was served after the flood");
    // The daemon and the running command survived.
    assert!(
        process_state(leader).is_some(),
        "the running command was killed"
    );
    assert!(
        daemon.child.try_wait().unwrap().is_none(),
        "the daemon exited"
    );
    drop(stream);
    daemon.stop().await;
}

#[tokio::test]
async fn sigterm_kills_running_work_and_removes_the_socket() {
    let daemon = Daemon::start().await;
    let mut stream = daemon.client.exec().await.unwrap();
    let (leader, descendant) = command_group!(stream, 60_000);
    daemon.stop().await;
    assert_group_drained(leader, descendant);
}

#[tokio::test]
async fn workload_processes_do_not_inherit_substrate_credential_env() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("guest.sock");
    let mut child = Command::new(env!("CARGO_BIN_EXE_bruh-sandbox-guestd"))
        .arg("serve")
        .arg(&socket)
        .env("BRUH_SANDBOX_TOKEN", "secret-bearer-token")
        .env("BRUH_SANDBOX_TOKEN_FILE", "/run/secret/token")
        .env("BRUH_SANDBOX_ACTOR_UID_FILE", "/run/ate-identity/uid")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !socket.exists() {
            assert!(child.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let client = Channel::guest(&socket).guest_service();
    let mut stream = client
        .run(pb::RunRequest {
            process: pb::ProcessSpec {
                shell: "printf '%s|%s|%s' \"${BRUH_SANDBOX_TOKEN-unset}\" \"${BRUH_SANDBOX_TOKEN_FILE-unset}\" \"${BRUH_SANDBOX_ACTOR_UID_FILE-unset}\"".into(),
                working_directory: "/".into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut stdout = Vec::new();
    while let Some(message) = stream.message().await.unwrap() {
        if let Some(Event::Stdout(data)) = message
            .to_owned_message()
            .event
            .into_option()
            .unwrap()
            .event
        {
            stdout.extend(data);
        }
    }
    assert_eq!(String::from_utf8_lossy(&stdout), "unset|unset|unset");
    child.kill().await.unwrap();
}

#[tokio::test]
async fn init_outside_pid1_and_removed_commands_start_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("guest.sock");
    for args in [
        vec!["init"],
        vec!["admin", "hold", FIRST],
        vec!["serve", "a"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_bruh-sandbox-guestd"))
            .args(args)
            .arg(&socket)
            .output()
            .await
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!Path::new(&socket).exists());
    }
}
