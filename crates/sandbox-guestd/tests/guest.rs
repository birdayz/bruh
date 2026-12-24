//! GuestService over a temporary Unix socket, in process, through the
//! generated client. No network, root or runtime namespace.
//! The daemon runs only in a Linux guest (docs/specs/platforms.md).
#![cfg(target_os = "linux")]
use bruh_sandbox_api::{
    client::Channel,
    pb::{
        self,
        __buffa::oneof::{exec_request::Input, process_event::Event, write_file_request::Part},
    },
    service::GuestServiceClient,
};
use bruh_sandbox_guestd::guest::{self, Gate};
use connectrpc::{ConnectError, ErrorCode};
use std::{
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const FIRST: &str = "00000000-0000-0000-0000-000000000001";
const SECOND: &str = "00000000-0000-0000-0000-000000000002";

struct Server {
    dir: tempfile::TempDir,
    gate: Arc<Gate>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
    client: GuestServiceClient<bruh_sandbox_api::client::Transport>,
}

impl Server {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("guest.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let gate = Gate::new();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn({
            let gate = gate.clone();
            async move {
                guest::serve(&listener, gate, async {
                    let _ = stopped.await;
                })
                .await
            }
        });
        let client = Channel::guest(&socket).guest_service();
        Self {
            dir,
            gate,
            stop: Some(stop),
            task,
            client,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn string(&self, name: &str) -> String {
        self.path(name).to_str().unwrap().into()
    }

    async fn idle(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.gate.idle())
            .await
            .expect("calls never finished their cleanup");
    }

    async fn stop(mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        (&mut self.task).await.unwrap();
        self.idle().await;
    }
}

fn spec(argv: &[&str]) -> pb::ProcessSpec {
    pb::ProcessSpec {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        working_directory: "/".into(),
        ..Default::default()
    }
}

fn shell(command: &str) -> pb::ProcessSpec {
    pb::ProcessSpec {
        shell: command.into(),
        working_directory: "/".into(),
        ..Default::default()
    }
}

#[derive(Default, Debug)]
struct Outcome {
    pid: u32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exited: Option<pb::ProcessExited>,
}

impl Outcome {
    fn add(&mut self, event: pb::ProcessEvent) {
        match event.event.expect("an event") {
            Event::Started(started) => {
                assert_eq!(self.pid, 0, "started twice");
                self.pid = started.pid;
            }
            Event::Stdout(data) => self.stdout.extend(data),
            Event::Stderr(data) => self.stderr.extend(data),
            Event::Exited(exited) => {
                assert!(self.exited.is_none(), "exited twice");
                self.exited = Some(*exited);
            }
        }
    }
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into()
    }
    fn exited(&self) -> &pb::ProcessExited {
        self.exited.as_ref().expect("exited")
    }
}

async fn run(
    client: &GuestServiceClient<bruh_sandbox_api::client::Transport>,
    process: pb::ProcessSpec,
    stdin: &[u8],
) -> Result<Outcome, ConnectError> {
    let mut stream = client
        .run(pb::RunRequest {
            process: process.into(),
            stdin: stdin.to_vec(),
            ..Default::default()
        })
        .await?;
    let mut outcome = Outcome::default();
    while let Some(message) = tokio::time::timeout(Duration::from_secs(10), stream.message())
        .await
        .expect("run stalled")?
    {
        outcome.add(message.to_owned_message().event.into_option().unwrap());
    }
    assert!(outcome.pid > 0);
    outcome.exited();
    Ok(outcome)
}

fn start(process: pb::ProcessSpec) -> pb::ExecRequest {
    pb::ExecRequest {
        input: Some(Input::Start(Box::new(process))),
        ..Default::default()
    }
}

fn input(input: Input) -> pb::ExecRequest {
    pb::ExecRequest {
        input: Some(input),
        ..Default::default()
    }
}

/// Reads exec events until `until` holds for the outcome or the stream ends.
macro_rules! read_until {
    ($stream:expr, $outcome:expr, $until:expr) => {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !$until(&$outcome) {
                match $stream.message().await.unwrap() {
                    Some(message) => {
                        $outcome.add(message.to_owned_message().event.into_option().unwrap())
                    }
                    None => break,
                }
            }
        })
        .await
        .expect("exec stalled")
    };
}

#[tokio::test]
async fn run_argv_shell_environment_directory_and_stdin() {
    let server = Server::start().await;
    let mut process = shell("pwd; echo \"$FOO $HOME_IS_SET\"; cat; echo oops >&2; exit 7");
    process.working_directory = server.string("");
    process.environment.insert("FOO".into(), "bar".into());
    process
        .environment
        .insert("HOME_IS_SET".into(), "yes".into());
    let outcome = run(&server.client, process, b"from stdin").await.unwrap();
    assert_eq!(
        outcome.stdout(),
        format!(
            "{}\nbar yes\nfrom stdin",
            server.dir.path().canonicalize().unwrap().display()
        )
    );
    assert_eq!(outcome.stderr, b"oops\n");
    assert_eq!(outcome.exited().exit_code, 7);
    assert_eq!(outcome.exited().signal, 0);
    assert!(!outcome.exited().timed_out);

    let outcome = run(&server.client, spec(&["printf", "%s|", "a b", "$c"]), b"")
        .await
        .unwrap();
    assert_eq!(outcome.stdout(), "a b|$c|");
    assert_eq!(outcome.exited().exit_code, 0);
    server.stop().await;
}

#[tokio::test]
async fn invalid_specs_are_rejected_before_starting() {
    let server = Server::start().await;
    let mut both = spec(&["true"]);
    both.shell = "true".into();
    let mut relative = spec(&["true"]);
    relative.working_directory = "tmp".into();
    let mut terminal = spec(&["true"]);
    terminal.terminal = pb::TerminalSize::default().into();
    for process in [both, spec(&[]), relative, terminal] {
        let error = run(&server.client, process, b"").await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument, "{error:?}");
    }
    let error = run(&server.client, spec(&["/nonexistent/binary"]), b"")
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    server.idle().await;
    server.stop().await;
}

#[tokio::test]
async fn timeout_kills_and_truncation_keeps_the_process_running() {
    let server = Server::start().await;
    let mut process = spec(&["sleep", "60"]);
    process.timeout_ms = 200;
    let begun = std::time::Instant::now();
    let outcome = run(&server.client, process, b"").await.unwrap();
    assert!(begun.elapsed() < Duration::from_secs(5));
    let exited = outcome.exited();
    assert!(exited.timed_out);
    assert_eq!((exited.exit_code, exited.signal), (128 + 9, 9));

    let mut process = shell("head -c 100000 /dev/zero; echo done >&2");
    process.output_limit_bytes = 1000;
    let outcome = run(&server.client, process, b"").await.unwrap();
    assert_eq!(outcome.stdout.len() + outcome.stderr.len(), 1000);
    assert!(outcome.exited().output_truncated);
    assert_eq!(outcome.exited().exit_code, 0);

    // Unlimited output streams under flow control, past any buffer.
    let outcome = run(&server.client, shell("head -c 3000000 /dev/zero"), b"")
        .await
        .unwrap();
    assert_eq!(outcome.stdout.len(), 3_000_000);
    assert!(!outcome.exited().output_truncated);
    server.stop().await;
}

#[tokio::test]
async fn exec_forwards_stdin_and_half_close_is_eof() {
    let server = Server::start().await;
    let mut stream = server.client.exec().await.unwrap();
    stream.send(start(shell("cat; echo end"))).await.unwrap();
    let mut outcome = Outcome::default();
    stream
        .send(input(Input::Stdin(b"one ".to_vec())))
        .await
        .unwrap();
    read_until!(stream, outcome, |o: &Outcome| o.stdout() == "one ");
    stream
        .send(input(Input::Stdin(b"two".to_vec())))
        .await
        .unwrap();
    stream.close_send();
    read_until!(stream, outcome, |o: &Outcome| o.exited.is_some());
    assert_eq!(outcome.stdout(), "one twoend\n");
    assert_eq!(outcome.exited().exit_code, 0);
    server.stop().await;
}

#[tokio::test]
async fn exec_terminal_is_a_tty_resizes_and_merges_stderr() {
    let server = Server::start().await;
    let mut stream = server.client.exec().await.unwrap();
    let mut process = shell(
        "test -t 0 && test -t 1 && test -t 2 && echo tty; echo \"term=$TERM\"; \
         stty size; echo err >&2; read line; stty size; echo \"got=$line\"",
    );
    process.terminal = pb::TerminalSize {
        rows: 24,
        columns: 80,
        ..Default::default()
    }
    .into();
    stream.send(start(process)).await.unwrap();
    let mut outcome = Outcome::default();
    read_until!(stream, outcome, |o: &Outcome| o.stdout().contains("err"));
    stream
        .send(input(Input::Resize(Box::new(pb::TerminalSize {
            rows: 40,
            columns: 100,
            ..Default::default()
        }))))
        .await
        .unwrap();
    stream
        .send(input(Input::Stdin(b"hello\n".to_vec())))
        .await
        .unwrap();
    read_until!(stream, outcome, |o: &Outcome| o.exited.is_some());
    let stdout = outcome.stdout().replace("\r\n", "\n");
    assert!(
        stdout.contains("tty\nterm=xterm-256color\n24 80\nerr\n"),
        "{stdout:?}"
    );
    assert!(stdout.contains("40 100\ngot=hello\n"), "{stdout:?}");
    assert!(outcome.stderr.is_empty());
    assert_eq!(outcome.exited().exit_code, 0);
    server.stop().await;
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

fn dead(pid: u32) -> bool {
    process_state(pid).is_none_or(|state| state == "Z" || state == "X")
}

#[tokio::test]
async fn signals_reach_the_group_and_cancelling_kills_it() {
    let server = Server::start().await;
    let mut stream = server.client.exec().await.unwrap();
    stream.send(start(spec(&["sleep", "60"]))).await.unwrap();
    let mut outcome = Outcome::default();
    read_until!(stream, outcome, |o: &Outcome| o.pid != 0);
    stream.send(input(Input::Signal(15))).await.unwrap();
    read_until!(stream, outcome, |o: &Outcome| o.exited.is_some());
    assert_eq!(
        (outcome.exited().exit_code, outcome.exited().signal),
        (128 + 15, 15)
    );

    let mut stream = server.client.exec().await.unwrap();
    stream
        .send(start(shell(
            "echo $$; sleep 60 </dev/null >/dev/null 2>&1 & echo $!; wait",
        )))
        .await
        .unwrap();
    let mut outcome = Outcome::default();
    read_until!(stream, outcome, |o: &Outcome| o.stdout().lines().count()
        >= 2);
    let pids: Vec<u32> = outcome
        .stdout()
        .lines()
        .map(|l| l.parse().unwrap())
        .collect();
    let guest = server
        .client
        .get_guest(pb::GetGuestRequest::default())
        .await;
    assert_eq!(guest.unwrap().into_owned().active_calls, 1);
    assert_eq!(
        server
            .client
            .hold(pb::HoldRequest {
                token: FIRST.into(),
                ..Default::default()
            })
            .await
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
    drop(stream);
    server.idle().await;
    assert!(dead(pids[0]) && dead(pids[1]), "cancelled group survived");
    server.stop().await;
}

async fn write(
    server: &Server,
    header: pb::WriteFileHeader,
    chunks: &[&[u8]],
) -> Result<u64, ConnectError> {
    let mut requests = vec![pb::WriteFileRequest {
        part: Some(Part::Header(Box::new(header))),
        ..Default::default()
    }];
    for chunk in chunks {
        requests.push(pb::WriteFileRequest {
            part: Some(Part::Data(chunk.to_vec())),
            ..Default::default()
        });
    }
    Ok(server
        .client
        .write_file(futures_util::stream::iter(requests))
        .await?
        .into_owned()
        .bytes_written)
}

async fn read(
    server: &Server,
    path: &str,
    offset: u64,
    length: u64,
) -> Result<Vec<Vec<u8>>, ConnectError> {
    let mut stream = server
        .client
        .read_file(pb::ReadFileRequest {
            path: path.into(),
            offset,
            length,
            ..Default::default()
        })
        .await?;
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.message().await? {
        chunks.push(chunk.to_owned_message().data);
    }
    Ok(chunks)
}

fn header(path: String) -> pb::WriteFileHeader {
    pb::WriteFileHeader {
        path,
        ..Default::default()
    }
}

#[tokio::test]
async fn files_write_read_append_and_make_directories() {
    let server = Server::start().await;
    let path = server.string("a/b/file");
    let error = write(&server, header(path.clone()), &[b"x"])
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    let mut new = header(path.clone());
    new.create_parents = true;
    new.mode = 0o640;
    let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    assert_eq!(
        write(&server, new, &[&big[..100_000], &big[100_000..]])
            .await
            .unwrap(),
        200_000
    );
    let mode = |p: &str| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(&path), 0o640);
    let chunks = read(&server, &path, 0, 0).await.unwrap();
    assert!(
        chunks
            .iter()
            .all(|c| !c.is_empty() && c.len() <= guest::files::CHUNK)
    );
    assert_eq!(chunks.concat(), big);
    assert_eq!(
        read(&server, &path, 10, 5).await.unwrap().concat(),
        &big[10..15]
    );
    assert!(read(&server, &path, 300_000, 0).await.unwrap().is_empty());

    // Replacing keeps the old mode; appending appends.
    write(&server, header(path.clone()), &[b"new"])
        .await
        .unwrap();
    assert_eq!(mode(&path), 0o640);
    let mut append = header(path.clone());
    append.append = true;
    write(&server, append, &[b" more"]).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"new more");
    let fresh = server.string("fresh");
    write(&server, header(fresh.clone()), &[]).await.unwrap();
    assert_eq!(mode(&fresh), 0o644);
    assert!(std::fs::read(&fresh).unwrap().is_empty());

    let error = read(&server, &server.string("missing"), 0, 0)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    let error = read(&server, "relative", 0, 0).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    let error = read(&server, &server.string("a"), 0, 0).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::FailedPrecondition);

    let mkdir = |path: String, parents| pb::MakeDirectoryRequest {
        path,
        parents,
        ..Default::default()
    };
    let deep = server.string("x/y/z");
    let error = server
        .client
        .make_directory(mkdir(deep.clone(), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    server
        .client
        .make_directory(mkdir(deep.clone(), true))
        .await
        .unwrap();
    server
        .client
        .make_directory(mkdir(deep.clone(), true))
        .await
        .unwrap();
    let error = server
        .client
        .make_directory(mkdir(deep.clone(), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::AlreadyExists);
    assert!(Path::new(&deep).is_dir());
    server.stop().await;
}

fn temporaries(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".bruh-write-"))
        .collect()
}

#[tokio::test]
async fn cancelled_and_failed_writes_leave_the_file_unchanged() {
    let server = Server::start().await;
    let path = server.string("file");
    std::fs::write(&path, b"old").unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tx.send(pb::WriteFileRequest {
        part: Some(Part::Header(Box::new(header(path.clone())))),
        ..Default::default()
    })
    .await
    .unwrap();
    tx.send(pb::WriteFileRequest {
        part: Some(Part::Data(b"partial".to_vec())),
        ..Default::default()
    })
    .await
    .unwrap();
    let client = server.client.clone();
    let call = tokio::spawn(async move {
        let requests = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|request| (request, rx))
        });
        client.write_file(requests).await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while temporaries(server.dir.path()).is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("write never started");
    call.abort();
    let _ = call.await;
    server.idle().await;
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
    assert!(temporaries(server.dir.path()).is_empty());

    // A second header fails the call; nothing is replaced.
    let requests = vec![
        pb::WriteFileRequest {
            part: Some(Part::Header(Box::new(header(path.clone())))),
            ..Default::default()
        },
        pb::WriteFileRequest {
            part: Some(Part::Header(Box::new(header(path.clone())))),
            ..Default::default()
        },
    ];
    let error = server
        .client
        .write_file(futures_util::stream::iter(requests))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    server.idle().await;
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
    assert!(temporaries(server.dir.path()).is_empty());
    server.stop().await;
}

#[tokio::test]
async fn a_process_that_exits_on_its_own_leaves_its_background_work_running() {
    let server = Server::start().await;
    let client = &server.client;
    // Same group (`nohup … &`) and a new session (`setsid`), output detached,
    // as a dev server would be started from a tool call.
    let started = run(
        client,
        shell(
            "nohup sleep 30 >/dev/null 2>&1 & echo $!; setsid sleep 31 >/dev/null 2>&1 & echo $!",
        ),
        b"",
    )
    .await
    .unwrap();
    assert_eq!(started.exited.as_ref().unwrap().exit_code, 0);
    let pids: Vec<u32> = String::from_utf8(started.stdout)
        .unwrap()
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    tokio::time::sleep(Duration::from_millis(200)).await;
    for &pid in &pids {
        assert!(
            !dead(pid),
            "background process {pid} was killed with its call"
        );
    }
    // Released processes are workload processes, not an unfinished call.
    client.hold(hold(FIRST)).await.unwrap();
    client.release(release(FIRST)).await.unwrap();
    for pid in pids {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    server.stop().await;
}

fn hold(token: &str) -> pb::HoldRequest {
    pb::HoldRequest {
        token: token.into(),
        ..Default::default()
    }
}

fn release(token: &str) -> pb::ReleaseRequest {
    pb::ReleaseRequest {
        token: token.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn hold_and_release_fence_work_calls() {
    let server = Server::start().await;
    let client = &server.client;
    client.hold(hold(FIRST)).await.unwrap();
    client.hold(hold(FIRST)).await.unwrap();
    let status = client
        .get_guest(pb::GetGuestRequest::default())
        .await
        .unwrap()
        .into_owned();
    assert_eq!(
        (status.active_calls, status.hold_token.as_str()),
        (0, FIRST)
    );
    assert!(!status.version.is_empty());
    assert_eq!(
        client.hold(hold(SECOND)).await.unwrap_err().code,
        ErrorCode::FailedPrecondition
    );
    assert_eq!(
        run(client, spec(&["true"]), b"").await.unwrap_err().code,
        ErrorCode::Unavailable
    );
    assert_eq!(
        read(&server, "/", 0, 0).await.unwrap_err().code,
        ErrorCode::Unavailable
    );
    assert_eq!(
        client.release(release(SECOND)).await.unwrap_err().code,
        ErrorCode::FailedPrecondition
    );
    assert_eq!(
        client.hold(hold("nope")).await.unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    client.release(release(FIRST)).await.unwrap();
    client.release(release(FIRST)).await.unwrap();
    client.release(release(SECOND)).await.unwrap();
    run(client, spec(&["true"]), b"").await.unwrap();
    // A finished call has already finished its cleanup.
    client.hold(hold(SECOND)).await.unwrap();
    client.release(release(SECOND)).await.unwrap();
    server.stop().await;
}

fn blocked_fifo_open() -> bool {
    std::fs::read_dir("/proc/self/task").unwrap().any(|entry| {
        entry
            .ok()
            .and_then(|entry| std::fs::read_to_string(entry.path().join("wchan")).ok())
            .is_some_and(|name| name.trim() == "wait_for_partner")
    })
}

#[tokio::test]
async fn cancelled_blocking_file_work_stays_active_until_the_syscall_returns() {
    let server = Server::start().await;
    let fifo = server.path("fifo");
    let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let client = server.client.clone();
    let path = fifo.to_str().unwrap().to_owned();
    let call = tokio::spawn(async move {
        let _ = client
            .read_file(pb::ReadFileRequest {
                path,
                ..Default::default()
            })
            .await;
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !blocked_fifo_open() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("never reached the blocking open");
    call.abort();
    let _ = call.await;
    for _ in 0..3 {
        assert_eq!(
            server.client.hold(hold(FIRST)).await.unwrap_err().code,
            ErrorCode::Unavailable
        );
        assert!(blocked_fifo_open());
    }
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap(),
    );
    server.idle().await;
    server.client.hold(hold(FIRST)).await.unwrap();
    server.stop().await;
}

/// A loopback port that refuses connections for as long as the sockets live.
///
/// The guest dials 127.0.0.1 and falls back to ::1, so the port must be closed
/// on both. A port found by binding and dropping a listener is free for the
/// next bind anywhere: a concurrent test's `bind(…:0)` (the IPv6 connect test
/// listens on `[::1]:0`) can be handed the same number and accept the
/// connection. Sockets bound but never listening hold the number on both
/// addresses and still answer a connect with a reset.
fn closed_port() -> (u16, Vec<tokio::net::TcpSocket>) {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    loop {
        let v4 = tokio::net::TcpSocket::new_v4().unwrap();
        v4.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let port = v4.local_addr().unwrap().port();
        let Ok(v6) = tokio::net::TcpSocket::new_v6() else {
            return (port, vec![v4]);
        };
        match v6.bind(SocketAddr::from((Ipv6Addr::LOCALHOST, port))) {
            Ok(()) => return (port, vec![v4, v6]),
            // No IPv6 loopback here: nothing can listen on ::1 either.
            Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable => {
                return (port, vec![v4]);
            }
            // The number is taken on ::1; try another.
            Err(_) => continue,
        }
    }
}

fn connect_start(port: u16) -> pb::ConnectRequest {
    pb::ConnectRequest {
        part: Some(pb::__buffa::oneof::connect_request::Part::Start(Box::new(
            pb::ConnectStart {
                port: port.into(),
                ..Default::default()
            },
        ))),
        ..Default::default()
    }
}

fn connect_data(data: &[u8]) -> pb::ConnectRequest {
    pb::ConnectRequest {
        part: Some(pb::__buffa::oneof::connect_request::Part::Data(
            data.to_vec(),
        )),
        ..Default::default()
    }
}

#[tokio::test]
async fn connect_carries_tcp_both_ways_and_half_close_shuts_down_writes() {
    use pb::__buffa::oneof::connect_response::Part;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = Server::start().await;
    // Echoes everything, then after our EOF sends a trailer and closes.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut received = Vec::new();
        let mut buf = [0; 1024];
        loop {
            let n = socket.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
            socket.write_all(&buf[..n]).await.unwrap();
        }
        socket.write_all(b"|eof").await.unwrap();
        received
    });
    let mut stream = server.client.connect().await.unwrap();
    stream.send(connect_start(port)).await.unwrap();
    let first = stream.message().await.unwrap().unwrap().to_owned_message();
    assert!(matches!(first.part, Some(Part::Connected(_))));
    let status = server
        .client
        .get_guest(pb::GetGuestRequest::default())
        .await
        .unwrap()
        .into_owned();
    assert_eq!(status.active_calls, 1);
    stream.send(connect_data(b"hello ")).await.unwrap();
    stream.send(connect_data(b"world")).await.unwrap();
    let mut echoed = Vec::new();
    while echoed.len() < 11 {
        match stream
            .message()
            .await
            .unwrap()
            .unwrap()
            .to_owned_message()
            .part
        {
            Some(Part::Data(data)) => echoed.extend(data),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(echoed, b"hello world");
    stream.close_send();
    let mut rest = Vec::new();
    while let Some(message) = stream.message().await.unwrap() {
        if let Some(Part::Data(data)) = message.to_owned_message().part {
            rest.extend(data);
        }
    }
    assert_eq!(rest, b"|eof");
    assert_eq!(peer.await.unwrap(), b"hello world");
    server.idle().await;
    server.stop().await;
}

#[tokio::test]
async fn connect_default_reaches_an_ipv6_only_service() {
    use pb::__buffa::oneof::connect_response::Part;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = Server::start().await;
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut stream = server.client.connect().await.unwrap();
    stream.send(connect_start(port)).await.unwrap();
    let first = stream.message().await.unwrap().unwrap().to_owned_message();
    assert!(matches!(first.part, Some(Part::Connected(_))));
    let (mut socket, _) = listener.accept().await.unwrap();
    stream.send(connect_data(b"request")).await.unwrap();
    let mut request = [0; 7];
    socket.read_exact(&mut request).await.unwrap();
    assert_eq!(&request, b"request");
    socket.write_all(b"ipv6 response").await.unwrap();
    socket.shutdown().await.unwrap();
    let mut received = Vec::new();
    while let Some(message) = stream.message().await.unwrap() {
        if let Some(Part::Data(data)) = message.to_owned_message().part {
            received.extend(data);
        }
    }
    assert_eq!(received, b"ipv6 response");
    server.idle().await;
    server.stop().await;
}

#[tokio::test]
async fn connect_to_a_closed_port_is_unavailable_and_cancel_closes_the_socket() {
    use tokio::io::AsyncReadExt;
    let server = Server::start().await;
    let (closed, _reserved) = closed_port();
    let mut stream = server.client.connect().await.unwrap();
    stream.send(connect_start(closed)).await.unwrap();
    let error = stream.message().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable, "{error:?}");
    let mut stream = server.client.connect().await.unwrap();
    stream.send(connect_start(0)).await.unwrap();
    assert_eq!(
        stream.message().await.unwrap_err().code,
        ErrorCode::InvalidArgument
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut stream = server.client.connect().await.unwrap();
    stream.send(connect_start(port)).await.unwrap();
    let (mut socket, _) = listener.accept().await.unwrap();
    stream.message().await.unwrap().unwrap();
    drop(stream);
    // The guest closes its end when the call is cancelled.
    let mut buf = [0; 1];
    let n = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buf))
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(n, 0);
    server.idle().await;
    server.stop().await;
}

#[tokio::test]
async fn writes_go_through_symlinks_and_replace_atomically() {
    use std::os::unix::fs::symlink;
    let server = Server::start().await;
    let root = server.dir.path();
    // A relative link to a file: the target changes, the link stays a link.
    std::fs::write(root.join("AGENTS.md"), b"old").unwrap();
    symlink("AGENTS.md", root.join("CLAUDE.md")).unwrap();
    write(&server, header(server.string("CLAUDE.md")), &[b"new"])
        .await
        .unwrap();
    assert!(
        std::fs::symlink_metadata(root.join("CLAUDE.md"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(root.join("AGENTS.md")).unwrap(), b"new");

    // A chain ending in another directory: the temporary file lives there.
    std::fs::create_dir(root.join("elsewhere")).unwrap();
    std::fs::write(root.join("elsewhere/target"), b"old").unwrap();
    symlink(root.join("elsewhere/target"), root.join("hop")).unwrap();
    symlink("hop", root.join("chain")).unwrap();
    write(&server, header(server.string("chain")), &[b"chained"])
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(root.join("elsewhere/target")).unwrap(),
        b"chained"
    );
    assert!(temporaries(&root.join("elsewhere")).is_empty());

    // A dangling link creates its target, with parents when asked.
    symlink("missing/created", root.join("dangling")).unwrap();
    let mut create = header(server.string("dangling"));
    create.create_parents = true;
    write(&server, create, &[b"made"]).await.unwrap();
    assert_eq!(
        std::fs::read(root.join("missing/created")).unwrap(),
        b"made"
    );
    let mut append = header(server.string("dangling"));
    append.append = true;
    write(&server, append, &[b"+"]).await.unwrap();
    assert_eq!(
        std::fs::read(root.join("missing/created")).unwrap(),
        b"made+"
    );

    // A link to a directory is refused, and a loop is an error, not a hang.
    symlink("elsewhere", root.join("dirlink")).unwrap();
    assert!(
        write(&server, header(server.string("dirlink")), &[b"x"])
            .await
            .is_err()
    );
    symlink("loop-b", root.join("loop-a")).unwrap();
    symlink("loop-a", root.join("loop-b")).unwrap();
    let error = write(&server, header(server.string("loop-a")), &[b"x"])
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::FailedPrecondition);

    // Replacing gives the path a new inode: a hard link keeps the old bytes.
    std::fs::write(root.join("linked"), b"old").unwrap();
    std::fs::hard_link(root.join("linked"), root.join("other-link")).unwrap();
    write(&server, header(server.string("linked")), &[b"new"])
        .await
        .unwrap();
    assert_eq!(std::fs::read(root.join("linked")).unwrap(), b"new");
    assert_eq!(std::fs::read(root.join("other-link")).unwrap(), b"old");

    // A name near NAME_MAX still works: the temporary name does not embed it.
    let long = "n".repeat(250);
    write(&server, header(server.string(&long)), &[b"long"])
        .await
        .unwrap();
    assert_eq!(std::fs::read(root.join(&long)).unwrap(), b"long");
    assert!(temporaries(root).is_empty());
    server.stop().await;
}

#[tokio::test]
async fn a_writable_file_in_a_read_only_directory_is_written_in_place() {
    let server = Server::start().await;
    let locked = server.path("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("file"), b"old contents").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let result = write(&server, header(server.string("locked/file")), &[b"new"]).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    result.unwrap();
    assert_eq!(std::fs::read(locked.join("file")).unwrap(), b"new");
    server.stop().await;
}

/// Whether this process has `path` open, and the sizes of its unnamed
/// staging files.
fn open_files(path: &Path) -> (bool, Vec<u64>) {
    let mut open = false;
    let mut staged = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
        let Ok(link) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let link = link.to_string_lossy().into_owned();
        if Path::new(&link) == path {
            open = true;
        } else if link.contains("/.bruh-write-")
            && link.ends_with(" (deleted)")
            && let Ok(metadata) = std::fs::metadata(entry.path())
        {
            staged.push(metadata.len());
        }
    }
    (open, staged)
}

#[tokio::test]
async fn a_cancelled_write_in_a_read_only_directory_leaves_the_file_unchanged() {
    let server = Server::start().await;
    let locked = server.path("locked");
    std::fs::create_dir(&locked).unwrap();
    let file = locked.join("file");
    std::fs::write(&file, b"old contents").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let partial = vec![b'x'; 4321];
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    for part in [
        Part::Header(Box::new(header(server.string("locked/file")))),
        Part::Data(partial.clone()),
    ] {
        tx.send(pb::WriteFileRequest {
            part: Some(part),
            ..Default::default()
        })
        .await
        .unwrap();
    }
    let client = server.client.clone();
    let call = tokio::spawn(async move {
        let requests = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|request| (request, rx))
        });
        client.write_file(requests).await
    });
    // The target is open and the data has arrived; the stream has not ended.
    let arrived = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (open, staged) = open_files(&file);
            if open && staged.contains(&(partial.len() as u64)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    call.abort();
    let _ = call.await;
    server.idle().await;
    let contents = std::fs::read(&file).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        contents == b"old contents",
        "the cancelled write changed the file to {} bytes",
        contents.len()
    );
    arrived.expect("the write never received its data");
    drop(tx);
    server.stop().await;
}

#[tokio::test]
async fn a_new_file_in_a_read_only_directory_is_permission_denied() {
    let server = Server::start().await;
    let locked = server.path("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let result = write(&server, header(server.string("locked/new")), &[b"new"]).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = result.unwrap_err();
    assert_eq!(error.code, ErrorCode::PermissionDenied, "{error:?}");
    assert!(!locked.join("new").exists());
    server.stop().await;
}

#[tokio::test]
async fn cancelling_a_terminal_exec_kills_jobs_in_other_process_groups() {
    let server = Server::start().await;
    let pidfile = server.path("job");
    let mut stream = server.client.exec().await.unwrap();
    let mut process = shell(&format!(
        "set -m; sleep 600 & echo $! > {}; wait",
        pidfile.display()
    ));
    process.terminal = pb::TerminalSize {
        rows: 24,
        columns: 80,
        ..Default::default()
    }
    .into();
    stream.send(start(process)).await.unwrap();
    let job: u32 = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    drop(stream);
    server.idle().await;
    assert!(
        dead(job),
        "a job-control job outlived its cancelled terminal"
    );
    server.stop().await;
}

/// A peer that stops answering without closing its connection (a stopped
/// host proxy, a wedged bridge) loses the connection to keepalive pings, and
/// its calls with it, so their process groups drain.
#[tokio::test]
async fn a_silent_peer_loses_its_connection_and_its_calls() {
    let gate = Gate::new();
    let (server_io, mut server_relay) = tokio::io::duplex(1 << 20);
    let served = tokio::spawn(guest::serve_connection(
        server_io,
        guest::Guest::new(gate.clone()).service(),
    ));
    let (client_io, mut client_relay) = tokio::io::duplex(1 << 20);
    let client_io = std::sync::Mutex::new(Some(client_io));
    let channel = Channel::with_connector(tower::service_fn(move |_: http::Uri| {
        let io = client_io.lock().unwrap().take();
        async move {
            io.map(hyper_util::rt::TokioIo::new)
                .ok_or_else(|| std::io::Error::other("one connection only"))
        }
    }));
    // Relays both ways until frozen; then keeps both ends open, unread.
    let (freeze, frozen) = tokio::sync::oneshot::channel::<()>();
    let relay = tokio::spawn(async move {
        tokio::select! {
            _ = tokio::io::copy_bidirectional(&mut client_relay, &mut server_relay) => {}
            _ = frozen => {}
        }
        (client_relay, server_relay)
    });
    let client = channel.guest_service();
    let mut stream = client.exec().await.unwrap();
    stream.send(start(spec(&["sleep", "600"]))).await.unwrap();
    let mut outcome = Outcome::default();
    read_until!(stream, outcome, |o: &Outcome| o.pid != 0);
    assert_eq!(gate.status().0, 1);
    freeze.send(()).unwrap();
    let silent = relay.await.unwrap();
    // Virtual time only while nothing but the connection's timers can move.
    tokio::time::pause();
    let ended = tokio::time::timeout(Duration::from_secs(120), served).await;
    tokio::time::resume();
    assert!(
        matches!(ended, Ok(Ok(()))),
        "the connection outlived its silent peer: {ended:?}"
    );
    tokio::time::timeout(Duration::from_secs(5), gate.idle())
        .await
        .expect("the silent peer's call was never cleaned up");
    assert_eq!(gate.status().0, 0);
    assert!(dead(outcome.pid), "the silent peer's process survived");
    drop((silent, stream, client, channel));
}

#[tokio::test]
async fn connections_beyond_the_limit_are_closed_and_the_others_keep_working() {
    use tokio::io::AsyncReadExt;
    let server = Server::start().await;
    // The client's connection carries a running call.
    let mut stream = server.client.exec().await.unwrap();
    stream.send(start(spec(&["cat"]))).await.unwrap();
    let mut outcome = Outcome::default();
    read_until!(stream, outcome, |o: &Outcome| o.pid != 0);
    let socket = server.path("guest.sock");
    let mut served = Vec::new();
    for _ in 1..guest::MAX_CONNECTIONS {
        served.push(tokio::net::UnixStream::connect(&socket).await.unwrap());
    }
    // Accepted in order: this one finds the limit reached.
    let mut beyond = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let mut buf = [0; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), beyond.read(&mut buf))
        .await
        .expect("a connection beyond the limit was served");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    // It was the new connection that was closed, not one being served.
    for connection in &served {
        let error = connection.try_read(&mut buf).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    }
    stream
        .send(input(Input::Stdin(b"still here".to_vec())))
        .await
        .unwrap();
    read_until!(stream, outcome, |o: &Outcome| o.stdout() == "still here");
    // Below the limit again, a new connection is served.
    drop(served);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let fresh = Channel::guest(&socket).guest_service();
            if fresh
                .get_guest(pb::GetGuestRequest::default())
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no new connection was served after the others closed");
    stream.close_send();
    read_until!(stream, outcome, |o: &Outcome| o.exited.is_some());
    assert_eq!(outcome.exited().exit_code, 0);
    server.stop().await;
}

/// `(ppid, pgrp, tpgid)` of a live process.
fn relations(pid: u32) -> Option<(u32, u32, i32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    Some((
        fields[1].parse().ok()?,
        fields[2].parse().ok()?,
        fields[5].parse().ok()?,
    ))
}

fn children(parent: u32) -> Vec<u32> {
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|&pid| relations(pid).is_some_and(|(ppid, _, _)| ppid == parent))
        .collect()
}

#[tokio::test]
async fn a_signal_under_a_terminal_reaches_the_foreground_job() {
    let server = Server::start().await;
    let mut stream = server.client.exec().await.unwrap();
    // Job control puts the foreground job into a process group of its own.
    let mut process = shell("set -m\nsleep 600\necho back");
    process.terminal = pb::TerminalSize {
        rows: 24,
        columns: 80,
        ..Default::default()
    }
    .into();
    stream.send(start(process)).await.unwrap();
    let mut outcome = Outcome::default();
    read_until!(stream, outcome, |o: &Outcome| o.pid != 0);
    let shell = outcome.pid;
    let job = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let foreground = children(shell).into_iter().find(|&pid| {
                relations(pid).is_some_and(|(_, pgrp, tpgid)| {
                    pgrp == pid && tpgid == pid as i32 && pgrp != shell
                })
            });
            if let Some(pid) = foreground {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the job never became the terminal's foreground");
    // SIGTERM, not SIGINT: bash ends itself when its foreground job dies of
    // SIGINT, whoever sent it. Sent to the shell's group, it would end the
    // shell instead of the job.
    stream
        .send(input(Input::Signal(libc::SIGTERM)))
        .await
        .unwrap();
    read_until!(stream, outcome, |o: &Outcome| o.exited.is_some());
    assert!(
        outcome.stdout().contains("back"),
        "the shell did not go on: {:?}",
        outcome.stdout()
    );
    assert_eq!(outcome.exited().exit_code, 0);
    assert!(dead(job), "the foreground job survived");
    server.stop().await;
}

#[tokio::test]
async fn a_background_process_holding_the_output_keeps_the_call_until_the_timeout() {
    let server = Server::start().await;
    let mut stream = server.client.exec().await.unwrap();
    // The background sleep keeps stdout open after the leader exits.
    let mut process = shell("echo $$; sleep 30 & echo $!");
    process.timeout_ms = 1000;
    stream.send(start(process)).await.unwrap();
    let mut outcome = Outcome::default();
    read_until!(stream, outcome, |o: &Outcome| o.stdout().lines().count()
        >= 2);
    let pids: Vec<u32> = outcome
        .stdout()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dead(pids[0]) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the leader never exited");
    read_until!(stream, outcome, |o: &Outcome| o.exited.is_some());
    let exited = outcome.exited();
    assert!(
        exited.timed_out,
        "the call ended with its leader: {exited:?}"
    );
    // The leader's own status: it exited before the timeout.
    assert_eq!((exited.exit_code, exited.signal), (0, 0));
    // `exited` follows cleanup: the background process is gone.
    assert!(dead(pids[1]), "the background process survived the timeout");
    server.stop().await;
}

/// Terminals this process had before the test: inherited, not ours.
fn inherited_terminals() -> Vec<String> {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .map(|link| link.to_string_lossy().into_owned())
        .filter(|link| link.starts_with("/dev/pt"))
        .collect()
}

/// A terminal is close-on-exec from the moment it exists: a process that
/// another call spawns at the same time never inherits it (an inherited
/// slave would also keep the terminal call open past its process's exit).
/// The window is a few syscalls wide, so this races many spawns against
/// many terminals.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrently_spawned_processes_never_inherit_a_terminal() {
    let server = Arc::new(Server::start().await);
    let inherited = inherited_terminals();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut terminals = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let server = server.clone();
        terminals.spawn(async move {
            for _ in 0..150 {
                let mut stream = server.client.exec().await.unwrap();
                let mut process = spec(&["true"]);
                process.terminal = pb::TerminalSize {
                    rows: 24,
                    columns: 80,
                    ..Default::default()
                }
                .into();
                stream.send(start(process)).await.unwrap();
                let mut outcome = Outcome::default();
                read_until!(stream, outcome, |o: &Outcome| o.exited.is_some());
                assert_eq!(outcome.exited().exit_code, 0);
            }
        });
    }
    let mut spawners = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let server = server.clone();
        let done = done.clone();
        let inherited = inherited.clone();
        spawners.spawn(async move {
            let mut runs = 0;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let outcome = run(&server.client, spec(&["ls", "-l", "/proc/self/fd"]), b"")
                    .await
                    .unwrap();
                let leaked: Vec<_> = outcome
                    .stdout()
                    .lines()
                    .filter_map(|line| line.split_once(" -> ").map(|(_, link)| link.to_owned()))
                    .filter(|link| link.starts_with("/dev/pt") && !inherited.contains(link))
                    .collect();
                assert!(leaked.is_empty(), "a spawned process inherited {leaked:?}");
                runs += 1;
            }
            runs
        });
    }
    while let Some(result) = terminals.join_next().await {
        result.unwrap();
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut runs = 0;
    while let Some(result) = spawners.join_next().await {
        runs += result.unwrap();
    }
    assert!(runs > 0);
    Arc::try_unwrap(server).ok().unwrap().stop().await;
}

/// Splits an HTTP/2 byte stream into whole frames.
fn frames(buffer: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    while buffer.len() >= 9 {
        let length = u32::from_be_bytes([0, buffer[0], buffer[1], buffer[2]]) as usize;
        if buffer.len() < 9 + length {
            break;
        }
        frames.push(buffer.drain(..9 + length).collect());
    }
    frames
}

/// Freezing the guest (`runsc pause` for a live snapshot) moves its clock
/// forward by the freeze's length. A keepalive ping in flight then must not
/// expire on the thaw before the peer could answer it.
#[tokio::test(start_paused = true)]
async fn a_freeze_with_a_ping_in_flight_keeps_the_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let gate = Gate::new();
    let (server_io, server_relay) = tokio::io::duplex(1 << 20);
    let served = tokio::spawn(guest::serve_connection(
        server_io,
        guest::Guest::new(gate.clone()).service(),
    ));
    let (client_io, client_relay) = tokio::io::duplex(1 << 20);
    let client_io = std::sync::Mutex::new(Some(client_io));
    // The client's own keepalive stays out of the way.
    let channel = Channel::with_connector_keepalive(
        tower::service_fn(move |_: http::Uri| {
            let io = client_io.lock().unwrap().take();
            async move {
                io.map(hyper_util::rt::TokioIo::new)
                    .ok_or_else(|| std::io::Error::other("one connection only"))
            }
        }),
        Duration::from_secs(3600),
        Duration::from_secs(3600),
    );
    // Frames from the guest pass while the way back is open; while it is
    // closed they are held, and a held ping is reported.
    let (open, mut opened) = tokio::sync::watch::channel(true);
    let ping_held = Arc::new(tokio::sync::Notify::new());
    let (mut server_read, mut server_write) = tokio::io::split(server_relay);
    let (mut client_read, mut client_write) = tokio::io::split(client_relay);
    tokio::spawn(async move { tokio::io::copy(&mut client_read, &mut server_write).await });
    tokio::spawn({
        let ping_held = ping_held.clone();
        async move {
            let (mut buffer, mut chunk) = (Vec::new(), [0; 4096]);
            while let Ok(n @ 1..) = server_read.read(&mut chunk).await {
                buffer.extend_from_slice(&chunk[..n]);
                for frame in frames(&mut buffer) {
                    if !*opened.borrow() {
                        // Type 6 is PING; flag 1 would be its ACK.
                        if frame[3] == 6 && frame[4] & 1 == 0 {
                            ping_held.notify_one();
                        }
                        let _ = opened.wait_for(|open| *open).await;
                    }
                    if client_write.write_all(&frame).await.is_err() {
                        return;
                    }
                }
            }
        }
    });
    let client = channel.guest_service();
    client
        .get_guest(pb::GetGuestRequest::default())
        .await
        .unwrap();
    open.send(false).unwrap();
    ping_held.notified().await;
    // The guest freezes with its ping unanswered, and thaws past the timeout.
    tokio::time::advance(Duration::from_secs(60)).await;
    // The answer needs a round trip after the thaw: the guest's timers run
    // first. (Virtual time: this only lets the runtime settle.)
    tokio::time::sleep(Duration::from_millis(100)).await;
    open.send(true).unwrap();
    let answered = tokio::time::timeout(
        Duration::from_secs(5),
        client.get_guest(pb::GetGuestRequest::default()),
    )
    .await;
    assert!(
        matches!(answered, Ok(Ok(_))),
        "the connection did not survive the freeze: {answered:?}"
    );
    assert!(!served.is_finished());
    drop((client, channel));
}
