use super::*;

#[test]
fn socket_path_prefers_an_absolute_runtime_dir() {
    assert_eq!(
        socket_path_from(Some("/run/user/1000".into()), Some("/home/u".into())),
        PathBuf::from("/run/user/1000/bruh/daemon.sock")
    );
    for runtime in [None, Some("relative".into())] {
        assert_eq!(
            socket_path_from(runtime, Some("/home/u".into())),
            PathBuf::from("/home/u/.bruh/run/daemon.sock")
        );
    }
}

#[test]
fn discovery_falls_back_to_the_home_socket_only_when_that_one_answers() {
    let runtime = Some(PathBuf::from("/run/user/1000"));
    let home = Some(PathBuf::from("/home/u"));
    let primary = PathBuf::from("/run/user/1000/bruh/daemon.sock");
    let fallback = PathBuf::from("/home/u/.bruh/run/daemon.sock");
    let only = |answering: &'static str| move |p: &Path| p == Path::new(answering);
    assert_eq!(
        discover_socket_path_from(runtime.clone(), home.clone(), |_| false),
        primary
    );
    assert_eq!(
        discover_socket_path_from(runtime.clone(), home.clone(), |_| true),
        primary
    );
    assert_eq!(
        discover_socket_path_from(
            runtime.clone(),
            home.clone(),
            only("/home/u/.bruh/run/daemon.sock")
        ),
        fallback
    );
    assert_eq!(discover_socket_path_from(None, home, |_| false), fallback);
}

#[test]
fn the_local_transport_asks_the_daemon_for_no_compression() {
    // An empty accept list is how a gRPC client says identity only: the
    // daemon then neither gzips every update nor makes this end inflate it.
    let config = super::local_config(super::AUTHORITY.parse().unwrap());
    assert!(config.compression().supported_encodings().is_empty());
    assert_eq!(config.compression().accept_encoding_header(), "");
    assert_eq!(config.request_compression(), None);
}

#[test]
fn the_local_transport_accepts_snapshots_beyond_the_rpc_default() {
    let config = super::local_config(super::AUTHORITY.parse().unwrap());
    assert!(config.default_max_message_size() >= Some(64 * 1024 * 1024));
    assert!(config.default_element_memory_limit() >= Some(64 * 1024 * 1024));
}

fn wait_until_socket_closed(path: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        match probe(path) {
            Ok(false) => return,
            Ok(true) => {}
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock) => {}
            Err(error) => panic!("unexpected socket closure probe error: {error:#}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "socket remained open after dropping its listener: {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// Linux only: macOS answers a connection to a full Unix-socket backlog with
// ECONNREFUSED, as it does when nothing listens, so there connect alone cannot
// tell a busy owner from a stale socket and the probe reads it as stale
// (github.com/birdayz/bruh/issues/67).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn discovery_probe_is_nonblocking_when_the_current_thread_cannot_accept() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("backlog.sock");
    let listener =
        socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
    let address = socket2::SockAddr::unix(&path).unwrap();
    listener.bind(&address).unwrap();
    listener.listen(1).unwrap();
    assert!(probe(&path).unwrap());
    let mut connections = Vec::new();
    let mut saturated = false;
    for _ in 0..64 {
        let connection =
            socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
        connection.set_nonblocking(true).unwrap();
        match connection.connect(&address) {
            Ok(()) => connections.push(connection),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                saturated = true;
                break;
            }
            Err(error) => panic!("unexpected connect error: {error}"),
        }
    }
    assert!(saturated, "listener backlog did not fill");
    let (entered, started) = std::sync::mpsc::sync_channel(0);
    let (returned, result) = std::sync::mpsc::channel();
    let probing = path.clone();
    let worker = std::thread::spawn(move || {
        entered.send(()).unwrap();
        returned.send(probe(&probing)).unwrap();
    });
    started
        .recv_timeout(Duration::from_secs(30))
        .expect("probe worker did not start");
    let error = result
        .recv_timeout(Duration::from_secs(30))
        .expect("probe blocked on the full backlog")
        .unwrap_err();
    worker.join().unwrap();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::WouldBlock
    );
    drop(listener);
    wait_until_socket_closed(&path);
    assert!(!probe(&path).unwrap());
    assert!(!probe(&temp.path().join("missing.sock")).unwrap());
}

#[test]
fn discovery_probe_rejects_a_foreign_peer_uid() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("peer.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let ours = unsafe { libc::geteuid() };
    let foreign = ours.wrapping_add(1);
    assert!(probe(&path).unwrap());
    assert!(probe_with_uid(&path, ours).unwrap());
    let error = probe_with_uid(&path, foreign).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("messaging socket is served by UID {foreign}, not {ours}")
    );
    assert!(probe(&path).unwrap());
}

#[cfg(target_os = "linux")]
fn kernel_credentials(socket: &socket2::Socket) -> libc::ucred {
    use std::os::fd::AsRawFd as _;

    let mut credentials = libc::ucred {
        pid: -1,
        uid: 0,
        gid: 0,
    };
    let mut size = std::mem::size_of_val(&credentials) as libc::socklen_t;
    assert_eq!(
        unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut size,
            )
        },
        0
    );
    assert_eq!(size as usize, std::mem::size_of_val(&credentials));
    credentials
}

#[cfg(target_os = "linux")]
#[test]
fn peer_uid_reads_unconnected_kernel_credentials_instead_of_our_uid() {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
    let credentials = kernel_credentials(&socket);
    assert_eq!(credentials.pid, 0);
    assert_eq!(credentials.uid, libc::uid_t::MAX);
    assert_eq!(credentials.gid, libc::gid_t::MAX);
    assert_ne!(credentials.uid, unsafe { libc::geteuid() });
    assert_eq!(peer_uid(&socket).unwrap(), libc::uid_t::MAX);
}

#[cfg(target_os = "linux")]
struct NamespaceProcess(std::process::Child);

#[cfg(target_os = "linux")]
impl NamespaceProcess {
    fn wait(&mut self) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "namespace child did not exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for NamespaceProcess {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if self.0.try_wait().is_ok_and(|status| status.is_some()) {
                return;
            }
            if std::time::Instant::now() >= deadline {
                let _ = self.0.kill();
                let _ = self.0.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(target_os = "linux")]
fn namespace_command() -> std::process::Command {
    let mut command = std::process::Command::new("unshare");
    command.args([
        "--user",
        "--map-auto",
        "--map-root-user",
        "--fork",
        "--kill-child",
    ]);
    command
}

#[cfg(target_os = "linux")]
#[test]
fn discovery_probe_rejects_a_kernel_authenticated_foreign_listener() {
    use std::io::Read as _;
    use std::process::Stdio;

    const CHILD_SOCKET: &str = "BRUH_TEST_FOREIGN_SOCKET";
    const CHILD_READY: &str = "BRUH_TEST_FOREIGN_READY";
    if let Some(path) = std::env::var_os(CHILD_SOCKET) {
        let ready = PathBuf::from(std::env::var_os(CHILD_READY).unwrap());
        let parent = unsafe { libc::getppid() };
        assert_eq!(unsafe { libc::geteuid() }, 0);
        assert_eq!(
            unsafe { libc::setresuid(1, 1, 1) },
            0,
            "namespace root cannot become UID 1: {}; see docs/guide.md#linux-test-prerequisites",
            std::io::Error::last_os_error()
        );
        // Changing credentials clears the inherited parent-death signal.
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) },
            0
        );
        assert_eq!(unsafe { libc::getppid() }, parent);
        assert_eq!(unsafe { libc::geteuid() }, 1);
        let path = PathBuf::from(path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        // Written whole, then renamed into place: the parent reads it as soon
        // as it exists.
        let partial = ready.with_extension("partial");
        std::fs::write(&partial, unsafe { libc::getpid() }.to_string()).unwrap();
        std::fs::rename(&partial, &ready).unwrap();
        let mut control = [0];
        assert_eq!(std::io::stdin().read(&mut control).unwrap(), 0);
        drop(listener);
        return;
    }

    let mut preflight = namespace_command();
    preflight
        .args(["cat", "/proc/self/uid_map"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut preflight = NamespaceProcess(preflight.spawn().unwrap_or_else(|error| {
        panic!(
            "cannot start required foreign-listener user-namespace preflight: {error}; \
             see README.md#linux-test-prerequisites"
        )
    }));
    let status = preflight.wait();
    let mut mapping = String::new();
    let mut diagnostics = String::new();
    preflight
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut mapping)
        .unwrap();
    preflight
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut diagnostics)
        .unwrap();
    assert!(
        status.success(),
        "required foreign-listener user-namespace preflight failed ({status}): {diagnostics}; \
         see README.md#linux-test-prerequisites"
    );
    let ours = unsafe { libc::geteuid() };
    let foreign = mapping
        .lines()
        .find_map(|line| {
            let fields: Vec<libc::uid_t> = line
                .split_whitespace()
                .map(str::parse)
                .collect::<Result<_, _>>()
                .ok()?;
            let [inside, outside, count] = fields.as_slice() else {
                return None;
            };
            (*inside <= 1 && 1 - *inside < *count).then(|| *outside + 1 - *inside)
        })
        .filter(|uid| *uid != ours);
    let foreign = foreign.unwrap_or_else(|| {
        panic!(
            "required foreign-listener preflight has no mapping of namespace UID 1 \
             to a host UID different from our UID {ours}: {mapping}; \
             see README.md#linux-test-prerequisites"
        )
    });

    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let path = temp.path().join("foreign.sock");
    let ready = temp.path().join("ready");
    let log_path = temp.path().join("child.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut command = namespace_command();
    command
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "socket::tests::discovery_probe_rejects_a_kernel_authenticated_foreign_listener",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_SOCKET, &path)
        .env(CHILD_READY, &ready)
        .stdin(Stdio::piped())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    let mut child = NamespaceProcess(command.spawn().unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !ready.exists() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "foreign listener exited before readiness: {}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        assert!(
            std::time::Instant::now() < deadline,
            "foreign listener did not become ready"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let pid: libc::pid_t = std::fs::read_to_string(&ready).unwrap().parse().unwrap();
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
    socket
        .connect(&socket2::SockAddr::unix(&path).unwrap())
        .unwrap();
    let credentials = kernel_credentials(&socket);
    assert_eq!(credentials.pid, pid);
    assert_eq!(credentials.uid, foreign);
    assert_eq!(std::fs::metadata(&path).unwrap().uid(), foreign);
    assert_ne!(credentials.uid, ours);
    eprintln!(
        "actual foreign listener kernel UID={} (namespace UID=1), own UID={ours}",
        credentials.uid
    );
    assert_eq!(peer_uid(&socket).unwrap(), foreign);
    let error = probe(&path).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("messaging socket is served by UID {foreign}, not {ours}")
    );
    drop(child.0.stdin.take());
    assert!(
        child.wait().success(),
        "{}",
        std::fs::read_to_string(&log_path).unwrap()
    );
}

#[test]
fn socket_dir_is_private_and_not_a_symlink_or_file() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("a/b/daemon.sock");
    prepare_socket_dir(&socket).unwrap();
    assert_eq!(
        std::fs::metadata(socket.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );

    let loose = temp.path().join("loose");
    std::fs::create_dir(&loose).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
    prepare_socket_dir(&loose.join("daemon.sock")).unwrap();
    assert_eq!(std::fs::metadata(&loose).unwrap().mode() & 0o777, 0o700);

    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&loose, &link).unwrap();
    let error = prepare_socket_dir(&link.join("daemon.sock")).unwrap_err();
    assert!(error.to_string().contains("symlink"), "{error:#}");
    std::fs::remove_file(link).unwrap();
    assert_eq!(std::fs::metadata(&loose).unwrap().mode() & 0o777, 0o700);

    let file = temp.path().join("file");
    std::fs::write(&file, "not a directory").unwrap();
    assert!(prepare_socket_dir(&file.join("daemon.sock")).is_err());
    assert_eq!(std::fs::read_to_string(file).unwrap(), "not a directory");
    assert!(prepare_socket_dir(Path::new("daemon.sock")).is_err());
}

#[tokio::test]
async fn bind_refuses_non_sockets_symlinks_and_live_daemons_but_replaces_stale_sockets() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("run/daemon.sock");
    prepare_socket_dir(&path).unwrap();
    std::fs::write(&path, "not a socket").unwrap();
    let error = bind(&path).unwrap_err();
    assert!(error.to_string().contains("not a socket"), "{error:#}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a socket");
    std::fs::remove_file(&path).unwrap();

    let target = temp.path().join("target.sock");
    let target_listener = UnixListener::bind(&target).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(
        bind(&path)
            .unwrap_err()
            .to_string()
            .contains("not a socket")
    );
    assert!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    std::fs::remove_file(&path).unwrap();
    drop(target_listener);

    let live = bind(&path).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    let inode = std::fs::metadata(&path).unwrap().ino();
    let error = bind(&path).unwrap_err();
    assert!(
        error.to_string().contains("another bruh service"),
        "{error:#}"
    );
    assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);

    drop(live);
    wait_until_socket_closed(&path);
    assert!(!probe(&path).unwrap());
    assert!(path.exists());
    let _replaced = bind(&path).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
}

#[test]
fn bind_preserves_socket_on_probe_resource_error() {
    const CHILD_SOCKET: &str = "BRUH_TEST_SOCKET_PROBE_RESOURCE_ERROR";
    if let Some(path) = std::env::var_os(CHILD_SOCKET) {
        let path = PathBuf::from(path);
        let before = std::fs::symlink_metadata(&path).unwrap();
        // Only this subprocess changes its limit: parallel tests and the live
        // listener in our parent retain their descriptors and resource limits.
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        limit.rlim_cur = limit.rlim_cur.min(64);
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let mut files = Vec::new();
        loop {
            match std::fs::File::open("/dev/null") {
                Ok(file) => files.push(file),
                Err(error) => {
                    assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                    break;
                }
            }
        }
        let result = bind(&path);
        let after = std::fs::symlink_metadata(&path);
        drop(files);

        let error = result.unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(libc::EMFILE),
            "{error:#}",
        );
        assert!(error.to_string().contains("probe"), "{error:#}");
        let after = after.expect("resource exhaustion must not unlink the socket");
        assert!(after.file_type().is_socket());
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("run/daemon.sock");
    prepare_socket_dir(&path).unwrap();
    let _live = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let before = std::fs::symlink_metadata(&path).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "socket::tests::bind_preserves_socket_on_probe_resource_error",
            "--test-threads=1",
        ])
        .env(CHILD_SOCKET, &path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr),
    );
    let after = std::fs::symlink_metadata(&path).unwrap();
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    std::os::unix::net::UnixStream::connect(&path).unwrap();
}

#[tokio::test(start_paused = true)]
async fn accept_resource_errors_back_off_before_retrying() {
    let attempts = std::cell::Cell::new(0);
    let started = tokio::time::Instant::now();
    let accepting = accept_with_backoff(
        || {
            let attempt = attempts.get();
            attempts.set(attempt + 1);
            std::future::ready(match attempt {
                0 => Err(std::io::Error::from_raw_os_error(libc::EMFILE)),
                1 => Err(std::io::Error::from_raw_os_error(libc::ENFILE)),
                _ => Ok(()),
            })
        },
        std::future::pending(),
    );
    tokio::pin!(accepting);
    for expected_attempts in [1, 2] {
        assert!(futures_util::poll!(&mut accepting).is_pending());
        assert_eq!(attempts.get(), expected_attempts);
        tokio::time::advance(Duration::from_millis(99)).await;
        assert!(futures_util::poll!(&mut accepting).is_pending());
        assert_eq!(attempts.get(), expected_attempts);
        tokio::time::advance(Duration::from_millis(1)).await;
    }
    assert_eq!(
        futures_util::poll!(&mut accepting),
        std::task::Poll::Ready(Some(())),
    );
    assert_eq!(attempts.get(), 3);
    assert_eq!(started.elapsed(), Duration::from_millis(200));
}

#[tokio::test(start_paused = true)]
async fn shutdown_interrupts_accept_and_resource_error_backoff() {
    for resource_error in [false, true] {
        let attempts = std::cell::Cell::new(0);
        let started = tokio::time::Instant::now();
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let accepting = accept_with_backoff(
            || {
                attempts.set(attempts.get() + 1);
                async move {
                    if resource_error {
                        Err::<(), _>(std::io::Error::from_raw_os_error(libc::EMFILE))
                    } else {
                        std::future::pending().await
                    }
                }
            },
            async { shutdown.await.unwrap() },
        );
        tokio::pin!(accepting);
        assert!(futures_util::poll!(&mut accepting).is_pending());
        assert_eq!(attempts.get(), 1);
        tokio::time::advance(Duration::from_millis(25)).await;
        assert!(futures_util::poll!(&mut accepting).is_pending());
        stop.send(()).unwrap();
        assert_eq!(
            futures_util::poll!(&mut accepting),
            std::task::Poll::Ready(None),
        );
        assert_eq!(attempts.get(), 1);
        assert_eq!(started.elapsed(), Duration::from_millis(25));
    }
}

#[tokio::test]
async fn connect_accepts_a_daemon_of_our_own_uid() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("run/daemon.sock");
    let listener = bind(&path).unwrap();
    let accepted = tokio::spawn(async move { listener.accept().await.unwrap() });
    // Keep our end open: macOS has no peer credentials once the peer closed.
    let _client = connect(&path).await.unwrap();
    let (stream, _) = accepted.await.unwrap();
    assert_eq!(stream.peer_cred().unwrap().uid(), unsafe {
        libc::geteuid()
    });
}
