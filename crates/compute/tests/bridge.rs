//! `bridge`: GuestService over a child process's stdio, against an in-process
//! guest daemon. The child is a stand-in for `docker exec … connect`: a relay
//! to the guest's socket, with a long-lived member in its process group.
use bruh_compute::client::{ChildStream, GuestComputer, bridge, bridge_with_keepalive};
use bruh_core::computer::{Computer, ExecRequest};
use bruh_sandbox_guestd::guest::{self, Gate};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Copies stdin to the socket and the socket to stdout, byte for byte.
const RELAY: &str = r#"
import os, socket, sys, threading
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
def up():
    while True:
        data = os.read(0, 65536)
        if not data:
            break
        s.sendall(data)
    s.shutdown(socket.SHUT_WR)
threading.Thread(target=up, daemon=True).start()
while True:
    data = s.recv(65536)
    if not data:
        break
    view = memoryview(data)
    while view:
        view = view[os.write(1, view):]
"#;

/// Serves a guest on a socket in `dir`.
fn guest(dir: &Path) -> PathBuf {
    let socket = dir.join("guest.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move { guest::serve(&listener, Gate::new(), std::future::pending()).await });
    socket
}

/// Each bridge appends "<relay pid> <group member pid>" to `spawned`.
fn relay(
    socket: &Path,
    spawned: &Path,
) -> impl Fn() -> tokio::process::Command + Send + Sync + 'static {
    let (socket, spawned) = (socket.to_owned(), spawned.to_owned());
    move || {
        let mut command = tokio::process::Command::new("sh");
        command
            .args([
                "-c",
                r#"sleep 600 </dev/null >/dev/null 2>&1 & echo "$$ $!" >> "$2"; exec python3 -c "$3" "$1""#,
                "relay",
            ])
            .arg(&socket)
            .arg(&spawned)
            .arg(RELAY)
            .process_group(0);
        command
    }
}

/// The first `n` bridges' (relay, group member) PIDs, once they all exist.
async fn spawned(path: &Path, n: usize) -> Vec<(i32, i32)> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let text = tokio::fs::read_to_string(path).await.unwrap_or_default();
            let pids: Vec<_> = text
                .lines()
                .filter_map(|line| {
                    let (relay, member) = line.split_once(' ')?;
                    Some((relay.parse().ok()?, member.parse().ok()?))
                })
                .collect();
            if pids.len() >= n {
                return pids[..n].to_vec();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bridge did not start")
}

async fn wait_for(path: &Path) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} never appeared", path.display()))
}

/// Gone or a zombie.
fn dead(pid: i32) -> bool {
    // ps reads the state on Linux and macOS alike; no output means no process.
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&out.stdout);
    let state = state.trim();
    state.is_empty() || state.starts_with('Z')
}

/// Kills `pids` if the test fails, so it leaves nothing behind.
struct Reap(Vec<i32>);
impl Drop for Reap {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for pid in &self.0 {
                unsafe { libc::kill(*pid, libc::SIGKILL) };
            }
        }
    }
}

async fn wait_dead(pids: &[i32]) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !pids.iter().all(|pid| dead(*pid)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a bridge's process group outlived it")
}

fn exec(command: &str, cwd: &Path) -> ExecRequest {
    ExecRequest {
        command: command.into(),
        cwd: cwd.into(),
        timeout: Duration::from_secs(30),
    }
}

#[tokio::test]
async fn a_dead_bridge_fails_its_calls_the_next_call_respawns_and_drop_kills_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let socket = guest(dir.path());
    let log = dir.path().join("spawned");
    let work = tempfile::tempdir().unwrap();
    let channel = bridge(relay(&socket, &log));
    let computer = Arc::new(GuestComputer::new(channel.guest_service()));
    computer.check().await.unwrap();
    let (first, member) = spawned(&log, 1).await[0];
    let mut reap = Reap(vec![first, member]);

    // A call in flight when its bridge dies fails, and is not replayed.
    let task = {
        let computer = computer.clone();
        let cwd = work.path().to_owned();
        tokio::spawn(async move {
            computer
                .exec(exec("echo x >> runs; touch started; sleep 30", &cwd))
                .await
        })
    };
    wait_for(&work.path().join("started")).await;
    unsafe { libc::kill(first, libc::SIGKILL) };
    let lost = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("a call outlived its bridge")
        .unwrap();
    assert!(lost.is_err());
    // The dead bridge's stream was dropped: its whole group is gone.
    wait_dead(&[first, member]).await;

    // The next call spawns a new bridge.
    let out = computer.exec(exec("cat runs", work.path())).await.unwrap();
    assert_eq!(out.output, b"x\n");
    let (second, member) = spawned(&log, 2).await[1];
    reap.0.extend([second, member]);
    assert_ne!(second, first);
    assert!(!dead(second) && !dead(member));

    // Dropping the computer drops the connection and kills its bridge's group.
    drop(computer);
    drop(channel);
    wait_dead(&[second, member]).await;
}

#[tokio::test]
async fn shutting_down_a_child_stream_closes_the_childs_stdin() {
    let mut command = tokio::process::Command::new("cat");
    command.process_group(0);
    let mut stream = ChildStream::spawn(command).unwrap();
    stream.write_all(b"half-closed").await.unwrap();
    stream.shutdown().await.unwrap();
    let mut echoed = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut echoed))
        .await
        .expect("the child never saw end of input")
        .unwrap();
    assert_eq!(echoed, b"half-closed");
}

/// A provider that freezes its guest on purpose (Docker's paused commit)
/// gives its bridge a keepalive timeout above the freeze: calls in flight
/// stall through it, where a short timeout fails them.
#[tokio::test]
async fn a_keepalive_timeout_above_a_freeze_keeps_calls_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let socket = guest(dir.path());
    let work = tempfile::tempdir().unwrap();
    let interval = Duration::from_millis(100);
    // "Short" only has to be below the freeze; it must stay well above the
    // scheduling stalls of a loaded machine, which would otherwise fail its
    // connection (and `check`) before the freeze, with nothing frozen.
    let mut reap = Reap(Vec::new());
    let mut bridges = Vec::new();
    for (name, timeout) in [
        ("short", Duration::from_secs(3)),
        ("tolerant", Duration::from_secs(60)),
    ] {
        let log = dir.path().join(name);
        let channel = bridge_with_keepalive(relay(&socket, &log), interval, timeout);
        let computer = Arc::new(GuestComputer::new(channel.guest_service()));
        computer.check().await.unwrap();
        let (relay, member) = spawned(&log, 1).await[0];
        reap.0.extend([relay, member]);
        let task = {
            let computer = computer.clone();
            let cwd = work.path().to_owned();
            let command =
                format!("touch {name}; while [ ! -e go ]; do sleep 0.01; done; printf {name}");
            tokio::spawn(async move { computer.exec(exec(&command, &cwd)).await })
        };
        wait_for(&work.path().join(name)).await;
        bridges.push((relay, task));
    }
    // Freeze both bridges: nothing crosses them, pings included.
    for (relay, _) in &bridges {
        unsafe { libc::kill(*relay, libc::SIGSTOP) };
    }
    let (_, short) = &bridges[0];
    tokio::time::timeout(Duration::from_secs(60), async {
        while !short.is_finished() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("an unanswered ping never failed the short-timeout connection");
    assert!(!bridges[1].1.is_finished());
    // Thaw: the tolerant connection's call completes.
    std::fs::write(work.path().join("go"), "").unwrap();
    for (relay, _) in &bridges {
        unsafe { libc::kill(*relay, libc::SIGCONT) };
    }
    let mut results = Vec::new();
    for (_, task) in bridges {
        results.push(
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .expect("a call outlived the freeze")
                .unwrap(),
        );
    }
    assert!(results[0].is_err());
    assert_eq!(results[1].as_ref().unwrap().output, b"tolerant");
}
