//! `GuestComputer` against an in-process guest daemon on a temporary socket.
use bruh_compute::client::GuestComputer;
use bruh_core::computer::{Computer, ExecRequest};
use bruh_sandbox_api::client::Channel;
use bruh_sandbox_guestd::guest::{self, Gate};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

struct Fixture {
    _dir: tempfile::TempDir,
    gate: Arc<Gate>,
    computer: Arc<GuestComputer>,
    /// The client side of the latest connection, to sever it.
    connection: Arc<Mutex<Option<std::os::unix::net::UnixStream>>>,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("guest.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let gate = Gate::new();
    tokio::spawn({
        let gate = gate.clone();
        async move { guest::serve(&listener, gate, std::future::pending()).await }
    });
    let connection = Arc::new(Mutex::new(None));
    let latest = connection.clone();
    let channel = Channel::with_connector(tower::service_fn(move |_: http::Uri| {
        let socket = socket.clone();
        let latest = latest.clone();
        async move {
            let stream = tokio::net::UnixStream::connect(&socket).await?;
            let std = stream.into_std()?;
            *latest.lock().unwrap() = Some(std.try_clone()?);
            let stream = tokio::net::UnixStream::from_std(std)?;
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
        }
    }));
    let computer = Arc::new(GuestComputer::new(channel.guest_service()));
    computer.check().await.unwrap();
    Fixture {
        _dir: dir,
        gate,
        computer,
        connection,
    }
}

fn exec(command: &str, cwd: &Path, millis: u64) -> ExecRequest {
    ExecRequest {
        command: command.into(),
        cwd: cwd.into(),
        timeout: Duration::from_millis(millis),
    }
}

#[tokio::test]
async fn files_round_trip_replace_and_fail_as_data() {
    let f = fixture().await;
    let client = &f.computer;
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("nested/deeper");
    let file = directory.join("data");
    client.create_dir_all(&directory).await.unwrap();
    client.create_dir_all(&directory).await.unwrap();
    let bytes = (0..3_000_000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    client.write(&file, &bytes).await.unwrap();
    assert_eq!(client.read(&file).await.unwrap(), bytes);
    client.write(&file, b"shorter").await.unwrap();
    assert_eq!(client.read(&file).await.unwrap(), b"shorter");
    client.write(&file, &[]).await.unwrap();
    assert!(client.read(&file).await.unwrap().is_empty());
    assert!(client.read(Path::new("relative")).await.is_err());
    let missing = client.read(&directory.join("missing")).await.unwrap_err();
    assert!(missing.to_string().contains("not_found"), "{missing:#}");
}

#[tokio::test]
async fn guests_without_the_native_probe_check_destinations_with_stat() {
    let f = fixture().await;
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("with spaces'and quotes");
    std::fs::write(&file, b"keep").unwrap();
    let link = temp.path().join("dangling link");
    std::os::unix::fs::symlink(temp.path().join("nowhere"), &link).unwrap();
    for (path, exists) in [
        (&file, true),
        (&link, true),
        (&temp.path().join("missing"), false),
    ] {
        let name = path.to_str().unwrap().to_owned();
        assert_eq!(
            f.computer.entry_exists_by_stat(name).await.unwrap(),
            exists,
            "{}",
            path.display()
        );
    }
    // A probe that fails is not absence.
    let under_file = file.join("child").to_str().unwrap().to_owned();
    assert!(f.computer.entry_exists_by_stat(under_file).await.is_err());
}

#[tokio::test]
async fn concurrent_commands_merge_output_and_bound_it() {
    let f = fixture().await;
    let mut jobs = tokio::task::JoinSet::new();
    for n in 0..64 {
        let client = f.computer.clone();
        jobs.spawn(async move {
            let out = client
                .exec(exec(
                    &format!("printf '{n}'; printf 'e' >&2; exit 7"),
                    Path::new("/tmp"),
                    5000,
                ))
                .await
                .unwrap();
            // Arrival order: stdout and stderr are separate pipes, so either
            // single write can come first.
            let (stdout_first, stderr_first) = (format!("{n}e"), format!("e{n}"));
            assert!(
                out.output == stdout_first.as_bytes() || out.output == stderr_first.as_bytes(),
                "{:?}",
                String::from_utf8_lossy(&out.output)
            );
            assert_eq!(out.exit_code, 7);
            assert!(!out.truncated);
        });
    }
    while let Some(result) = jobs.join_next().await {
        result.unwrap();
    }
    let out = f
        .computer
        .exec(exec("head -c 4000000 /dev/zero", Path::new("/tmp"), 5000))
        .await
        .unwrap();
    assert_eq!(out.output.len(), bruh_compute::client::OUTPUT_LIMIT);
    assert!(out.truncated);
    let out = f
        .computer
        .exec(exec("kill -TERM $$", Path::new("/tmp"), 5000))
        .await
        .unwrap();
    assert_eq!(out.exit_code, 128 + 15);
}

#[tokio::test]
async fn timeout_and_cancellation_kill_process_groups_without_closing_other_work() {
    let f = fixture().await;
    let client = &f.computer;
    let temp = tempfile::tempdir().unwrap();
    let error = client
        .exec(exec("sleep 30", temp.path(), 30))
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("timed out"), "{error:#}");
    // A zero (or sub-millisecond) deadline is not "no limit": nothing runs.
    for timeout in [Duration::ZERO, Duration::from_micros(500)] {
        let error = client
            .exec(ExecRequest {
                command: "touch ran".into(),
                cwd: temp.path().into(),
                timeout,
            })
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("timed out"), "{error:#}");
    }
    assert!(!temp.path().join("ran").exists());
    let task = {
        let client = client.clone();
        let cwd = temp.path().to_owned();
        tokio::spawn(async move {
            client
                .exec(exec(
                    "echo $$ > leader; sleep 30 & echo $! > child; wait",
                    &cwd,
                    30_000,
                ))
                .await
        })
    };
    let pids = wait_pids(temp.path()).await;
    task.abort();
    let _ = task.await;
    wait_dead(&pids).await;
    assert_eq!(
        client
            .exec(exec("printf alive", temp.path(), 5000))
            .await
            .unwrap()
            .output,
        b"alive"
    );
    tokio::time::timeout(Duration::from_secs(5), f.gate.idle())
        .await
        .unwrap();
}

#[tokio::test]
async fn transport_loss_kills_accepted_processes_and_does_not_replay() {
    let f = fixture().await;
    let temp = tempfile::tempdir().unwrap();
    let task = {
        let client = f.computer.clone();
        let cwd = temp.path().to_owned();
        tokio::spawn(async move {
            client
                .exec(exec(
                    "echo x >> runs; echo $$ > leader; sleep 30 & echo $! > child; wait",
                    &cwd,
                    30_000,
                ))
                .await
        })
    };
    let pids = wait_pids(temp.path()).await;
    let connection = f.connection.lock().unwrap().take().unwrap();
    connection.shutdown(std::net::Shutdown::Both).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("in-flight call did not fail promptly on transport shutdown")
            .unwrap()
            .is_err()
    );
    wait_dead(&pids).await;
    // The next call reconnects; the lost one was not sent again.
    assert_eq!(
        f.computer
            .exec(exec("cat runs", temp.path(), 5000))
            .await
            .unwrap()
            .output,
        b"x\n"
    );
}

async fn wait_pids(path: &Path) -> Vec<u32> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut pids = Vec::new();
            for name in ["leader", "child"] {
                if let Ok(text) = tokio::fs::read_to_string(path.join(name)).await
                    && let Ok(pid) = text.trim().parse()
                {
                    pids.push(pid);
                }
            }
            if pids.len() == 2 {
                return pids;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

async fn wait_dead(pids: &[u32]) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut alive = false;
            for pid in pids {
                if let Ok(stat) = tokio::fs::read_to_string(format!("/proc/{pid}/stat")).await {
                    let state = stat.rsplit_once(") ").unwrap().1.as_bytes()[0];
                    alive |= state != b'Z';
                }
            }
            if !alive {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("process group survived cancellation")
}
