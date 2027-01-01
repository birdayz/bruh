//! Private, bounded JSONL transport to the SDK bridge, never a shell command.
//!
//! A small supervisor thread owns the child and its temporary directory. It
//! reaps the leader and kills its remaining process group even if descendants
//! keep stdout open. Unlike an async cleanup task, it survives Tokio runtime
//! teardown. Actor drop signals the group synchronously; directory removal
//! follows reaping, not merely sending SIGKILL. This is process ownership, not
//! a sandbox for a program that deliberately escapes its process group.

use std::io::{self, Write};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Encoded JSON bytes, excluding the terminating newline.
pub(crate) const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;
/// Encoded JSON bytes, excluding the terminating newline.
pub(crate) const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// These native CLI credential overrides would otherwise bypass an explicitly
/// selected configuration directory. Defaults inherit them unchanged; only
/// configured actors remove them, without touching the parent's environment.
const AUTH_OVERRIDES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
];

/// The native CLI selection shared by bridge actors and direct CLI commands
/// that run in another directory. Never changes this process's environment.
pub(crate) fn native_environment(command: &mut Command, config_dir: Option<&Path>) -> Result<()> {
    if let Some(path) = std::env::var_os("PATH") {
        let cwd = std::env::current_dir()
            .context("claude-code-sdk: resolve executable search directory")?;
        let path = std::env::join_paths(std::env::split_paths(&path).map(|entry| cwd.join(entry)))
            .context("claude-code-sdk: resolve executable search path")?;
        command.env("PATH", path);
    }
    if let Some(config_dir) = config_dir {
        command.env("CLAUDE_CONFIG_DIR", config_dir);
        for name in AUTH_OVERRIDES {
            command.env_remove(name);
        }
    }
    Ok(())
}

/// A configured lifetime wins over ambient switches: Claude Code ranks
/// `FORCE_PROMPT_CACHING_5M` above the TTL variables.
pub(crate) fn cache_environment(command: &mut Command, ttl: crate::CacheTtl) {
    for name in [
        "CLAUDE_CODE_PROMPT_CACHE_TTL",
        "CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL",
    ] {
        command.env(name, ttl.as_str());
    }
    for name in ["FORCE_PROMPT_CACHING_5M", "ENABLE_PROMPT_CACHING_1H"] {
        command.env_remove(name);
    }
}

/// One exclusive bridge connection. The caller owns setup/request deadlines.
/// Canceling a receive preserves its partial frame. Canceling a send poisons
/// the actor: a partially delivered request must never be replayed or followed
/// by another request on the same stream. The lifecycle owner must drop it.
pub(crate) struct Actor {
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    frame: Vec<u8>,
    failed: bool,
    group: Arc<ProcessGroup>,
    stderr: Option<JoinHandle<()>>,
    finished: Option<oneshot::Receiver<io::Result<()>>>,
}

/// The signal and ownership fence are synchronized together: another thread
/// must not observe a retired group before SIGKILL was actually sent. The
/// supervisor also keeps the leader unreaped until this fence is retired.
struct ProcessGroup(Mutex<u32>);

impl ProcessGroup {
    fn kill(&self) {
        let mut owned = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if let Ok(pid) = i32::try_from(*owned)
            && pid > 1
        {
            // kill(0) targets our group; kill(-1) targets every permitted
            // process. Neither is a valid spawned actor's group identifier.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
        *owned = 0;
    }

    fn stopped(&self) -> bool {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) == 0
    }
}

/// Observe exit without reaping. A zombie leader pins its PID/PGID until we
/// signal the group; reaping first could recycle that ID for an unrelated
/// process group. Also used by the explicitly invoked npm installer.
pub(crate) fn leader_exited(pid: u32) -> io::Result<bool> {
    if pid <= 1 || i32::try_from(pid).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid child identifier",
        ));
    }
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(crate::sys::si_pid(&info) != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Owns cleanup on every path, including failure to start the supervisor.
/// Field order keeps the directory until after child cleanup.
struct Supervised {
    child: Child,
    group: Arc<ProcessGroup>,
    _directory: TempDir,
}

impl Supervised {
    fn wait(&mut self) -> io::Result<()> {
        let pid = self
            .child
            .id()
            .ok_or_else(|| io::Error::other("bridge child was already reaped"))?;
        loop {
            if self.group.stopped() {
                let _ = self.child.start_kill();
            }
            if leader_exited(pid)? {
                self.group.kill();
                return self
                    .child
                    .try_wait()?
                    .map(|_| ())
                    .ok_or_else(|| io::Error::other("bridge exit was not available"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Supervised {
    fn drop(&mut self) {
        self.group.kill();
        let _ = self.child.start_kill();
        // This normally observes an already reaped child. On a spawn failure
        // or panic it is the fallback that does not depend on a live runtime.
        // SIGKILL cannot be ignored; no stdout/stderr pipe is drained here.
        while matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Actor {
    pub(crate) async fn spawn(
        node: &Path,
        bridge: &Path,
        runtime_root: &Path,
        workspace: &Path,
        config_dir: Option<&Path>,
        route: crate::gateway::Route<'_>,
        cache_ttl: Option<crate::CacheTtl>,
    ) -> Result<Self> {
        let mut directories = std::fs::DirBuilder::new();
        directories.recursive(true);
        {
            use std::os::unix::fs::DirBuilderExt;
            directories.mode(0o700);
        }
        directories
            .create(runtime_root)
            .context("claude-code-sdk: create private runtime root")?;
        let runtime_root = std::fs::canonicalize(runtime_root)
            .context("claude-code-sdk: resolve private runtime root")?;
        let mut temporary = tempfile::Builder::new();
        temporary.prefix("actor-");
        {
            use std::os::unix::fs::PermissionsExt;
            temporary.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = temporary
            .tempdir_in(runtime_root)
            .context("claude-code-sdk: create private actor directory")?;
        // Resolve a relative script before changing cwd. A bare executable
        // name still uses PATH; a relative executable path must resolve here.
        let bridge = std::fs::canonicalize(bridge)
            .context("claude-code-sdk: bridge program is unavailable")?;
        let node = if node.components().count() > 1 && node.is_relative() {
            std::fs::canonicalize(node)
                .context("claude-code-sdk: Node executable is unavailable")?
        } else {
            node.to_path_buf()
        };
        let mut command = Command::new(node);
        command
            .arg(bridge)
            .current_dir(directory.path())
            .env("BRUH_SDK_WORKDIR", directory.path())
            .env("BRUH_SDK_CWD", workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        native_environment(&mut command, config_dir)?;
        if let Some(ttl) = cache_ttl {
            cache_environment(&mut command, ttl);
        }
        route.apply(&mut command).await?;
        command.process_group(0);
        let child = command
            .spawn()
            .context("claude-code-sdk: could not start SDK bridge")?;
        let group = Arc::new(ProcessGroup(Mutex::new(
            child
                .id()
                .context("claude-code-sdk: bridge has no process identifier")?,
        )));
        let mut supervised = Supervised {
            child,
            group: Arc::clone(&group),
            _directory: directory,
        };
        let input = supervised
            .child
            .stdin
            .take()
            .context("claude-code-sdk: bridge stdin is unavailable")?;
        let output = supervised
            .child
            .stdout
            .take()
            .context("claude-code-sdk: bridge stdout is unavailable")?;
        let mut stderr = supervised
            .child
            .stderr
            .take()
            .context("claude-code-sdk: bridge stderr is unavailable")?;
        let (finished_tx, finished_rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("sdk-bridge-reaper".into())
            .spawn(move || {
                let result = supervised.wait();
                // Kill remaining descendants before deleting session files;
                // all directory ownership stays in Rust, not in Node finally.
                drop(supervised);
                let _ = finished_tx.send(result);
            })
            .context("claude-code-sdk: could not supervise SDK bridge")?;
        let stderr = tokio::spawn(async move {
            let mut discarded = [0; 8192];
            while let Ok(n) = stderr.read(&mut discarded).await {
                if n == 0 {
                    break;
                }
            }
        });
        Ok(Self {
            input: Some(input),
            output: BufReader::new(output),
            frame: Vec::new(),
            failed: false,
            group,
            stderr: Some(stderr),
            finished: Some(finished_rx),
        })
    }

    /// Best-effort cache eligibility, not a liveness handshake. The supervisor
    /// observes an exited leader within its polling interval; a process can
    /// still exit immediately after a positive result. Never reuse a poisoned
    /// connection even if its process has not been reaped yet.
    pub(crate) fn is_alive(&self) -> bool {
        !self.failed && !self.group.stopped()
    }

    pub(crate) async fn send(&mut self, value: &Value) -> Result<()> {
        if !self.is_alive() {
            bail!("claude-code-sdk: bridge connection is no longer usable");
        }
        let bytes = encode_request(value)?;
        // A dropped write_all may have delivered a prefix. Leave this fence in
        // place unless the complete request and its delimiter were accepted.
        self.failed = true;
        let result = async {
            let input = self
                .input
                .as_mut()
                .context("claude-code-sdk: bridge stdin is closed")?;
            input
                .write_all(&bytes)
                .await
                .context("claude-code-sdk: writing bridge request failed")?;
            input
                .write_all(b"\n")
                .await
                .context("claude-code-sdk: writing bridge request delimiter failed")?;
            input
                .flush()
                .await
                .context("claude-code-sdk: flushing bridge request failed")?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => {
                self.failed = false;
                Ok(())
            }
            Err(error) => {
                self.stop();
                Err(error)
            }
        }
    }

    pub(crate) async fn receive(&mut self) -> Result<Value> {
        if self.failed {
            bail!("claude-code-sdk: bridge connection is no longer usable");
        }
        let result = self.read_frame().await;
        if result.is_err() {
            self.stop();
        }
        result
    }

    async fn read_frame(&mut self) -> Result<Value> {
        loop {
            let available = self
                .output
                .fill_buf()
                .await
                .context("claude-code-sdk: reading bridge response failed")?;
            if available.is_empty() {
                if self.frame.is_empty() {
                    bail!("claude-code-sdk: bridge stdout closed");
                }
                bail!("claude-code-sdk: bridge stdout ended mid-frame");
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let count = newline.unwrap_or(available.len());
            if count > MAX_FRAME_BYTES.saturating_sub(self.frame.len()) {
                bail!("claude-code-sdk: bridge response exceeds {MAX_FRAME_BYTES} bytes");
            }
            self.frame.extend_from_slice(&available[..count]);
            self.output.consume(count + usize::from(newline.is_some()));
            if newline.is_some() {
                let frame = std::mem::take(&mut self.frame);
                let text = std::str::from_utf8(&frame)
                    .map_err(|_| anyhow!("claude-code-sdk: bridge response is not UTF-8"))?;
                return serde_json::from_str(text)
                    .map_err(|_| anyhow!("claude-code-sdk: bridge response is not a JSON frame"));
            }
        }
    }

    /// Stop immediately and await reaping plus session-directory cleanup.
    /// Canceling this wait is safe: Drop still kills and the independent
    /// supervisor retains cleanup ownership. Calling shutdown twice is safe.
    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        self.stop();
        if let Some(finished) = self.finished.as_mut() {
            finished
                .await
                .context("claude-code-sdk: bridge supervisor stopped unexpectedly")?
                .context("claude-code-sdk: could not reap SDK bridge")?;
            self.finished = None;
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.failed = true;
        self.group.kill();
        self.input = None;
        if let Some(stderr) = self.stderr.take() {
            stderr.abort();
        }
    }
}

impl Drop for Actor {
    fn drop(&mut self) {
        self.stop();
    }
}

struct LimitedRequest(Vec<u8>);

impl Write for LimitedRequest {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_REQUEST_BYTES.saturating_sub(self.0.len()) {
            return Err(io::Error::other("SDK request limit exceeded"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_request(value: &Value) -> Result<Vec<u8>> {
    let mut bytes = LimitedRequest(Vec::new());
    serde_json::to_writer(&mut bytes, value).map_err(|_| {
        anyhow!("claude-code-sdk: encoded request exceeds {MAX_REQUEST_BYTES} bytes")
    })?;
    Ok(bytes.0)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use tokio::time::timeout;

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    struct Fixture {
        _program: TempDir,
        bridge: PathBuf,
        runtime: TempDir,
    }

    impl Fixture {
        fn new(script: &str) -> Self {
            let program = tempfile::tempdir().unwrap();
            // Metacharacters must be a literal argv path, never shell syntax.
            let bridge = program.path().join("bridge ; literal.sh");
            std::fs::write(&bridge, script).unwrap();
            std::fs::set_permissions(&bridge, std::fs::Permissions::from_mode(0o700)).unwrap();
            Self {
                _program: program,
                bridge,
                runtime: tempfile::tempdir().unwrap(),
            }
        }

        async fn spawn(&self) -> Actor {
            Actor::spawn(
                Path::new("/bin/sh"),
                &self.bridge,
                self.runtime.path(),
                self.runtime.path(),
                None,
                crate::gateway::Gateway::default().route(None),
                None,
            )
            .await
            .unwrap()
        }

        fn with_output(bytes: &[u8]) -> Self {
            let fixture = Self::new("cat \"$(dirname \"$0\")/output\"\n");
            std::fs::write(fixture._program.path().join("output"), bytes).unwrap();
            fixture
        }

        fn workdir(&self) -> PathBuf {
            std::fs::read_dir(self.runtime.path())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path()
        }
    }

    async fn received(actor: &mut Actor) -> Result<Value> {
        timeout(TEST_TIMEOUT, actor.receive())
            .await
            .expect("mock response timed out")
    }

    async fn cleaned(runtime: &Path) {
        timeout(TEST_TIMEOUT, async {
            while std::fs::read_dir(runtime).unwrap().next().is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("actor directory was not cleaned");
    }

    fn running(pid: u32) -> bool {
        // A killed descendant can await init's reaper in a container. It can
        // no longer execute or write session files; only our direct child can
        // be reaped by this process without changing global subreaper policy.
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some((_, tail)) = stat.rsplit_once(") ")
            && matches!(tail.as_bytes().first(), Some(b'Z' | b'X'))
        {
            return false;
        }
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    async fn stopped(pids: &[u32]) {
        timeout(TEST_TIMEOUT, async {
            while pids.iter().copied().any(running) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("an SDK process survived");
    }

    #[tokio::test]
    async fn relative_path_entries_survive_the_private_actor_directory() {
        const CHILD: &str = "BRUH_TEST_RELATIVE_SDK_PATH";
        if std::env::var_os(CHILD).is_none() {
            let launch = tempfile::tempdir().unwrap();
            let bin = launch.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            let claude = bin.join("claude");
            std::fs::write(&claude, "#!/bin/sh\nprintf '\"from-original-path\"'\n").unwrap();
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process::tests::relative_path_entries_survive_the_private_actor_directory",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("PATH", "bin::/usr/bin:/bin")
                .current_dir(launch.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let fixture = Fixture::new("printf '{\"cli\":'; claude; printf '}\\n'\n");
        let mut actor = fixture.spawn().await;
        assert_eq!(
            received(&mut actor).await.unwrap()["cli"],
            "from-original-path"
        );
        actor.shutdown().await.unwrap();
        cleaned(fixture.runtime.path()).await;
    }

    #[tokio::test]
    async fn literal_argv_private_workdir_and_jsonl_round_trip() {
        let fixture = Fixture::new(
            "[ \"$PWD\" = \"$BRUH_SDK_WORKDIR\" ] || exit 9\nprintf 'private' > session\nwhile IFS= read -r line; do printf '%s\\n' \"$line\"; done\n",
        );
        let mut actor = fixture.spawn().await;
        let workdir = fixture.workdir();
        assert_eq!(
            std::fs::metadata(&workdir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let value = serde_json::json!({"text":"new\nline", "n":4});
        actor.send(&value).await.unwrap();
        assert_eq!(received(&mut actor).await.unwrap(), value);
        assert_eq!(
            std::fs::read_to_string(workdir.join("session")).unwrap(),
            "private"
        );
        actor.shutdown().await.unwrap();
        actor.shutdown().await.unwrap();
        assert!(!workdir.exists());
    }

    #[tokio::test]
    async fn malformed_non_utf8_and_unterminated_frames_fail_without_echoing_contents() {
        for (bytes, expected) in [
            (
                b"{\"secret\":\"do-not-echo\"\n".as_slice(),
                "not a JSON frame",
            ),
            (b"\xff\n".as_slice(), "not UTF-8"),
            (b"{\"ok\":true}".as_slice(), "mid-frame"),
            (b"{\"truncated\":".as_slice(), "mid-frame"),
            (b"".as_slice(), "stdout closed"),
        ] {
            let fixture = Fixture::with_output(bytes);
            let mut actor = fixture.spawn().await;
            let error = received(&mut actor).await.unwrap_err();
            let text = format!("{error:#}");
            assert!(text.contains(expected), "{text}");
            assert!(!text.contains("do-not-echo"));
            actor.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn overlong_stdout_is_rejected_before_a_newline() {
        let fixture = Fixture::with_output(&vec![b'x'; MAX_FRAME_BYTES + 1]);
        let mut actor = fixture.spawn().await;
        let error = received(&mut actor).await.unwrap_err();
        assert!(error.to_string().contains("exceeds"), "{error}");
        assert!(actor.frame.len() <= MAX_FRAME_BYTES);
        actor.shutdown().await.unwrap();
    }

    #[test]
    fn outgoing_json_is_bounded_during_serialization() {
        let boundary = Value::String("x".repeat(MAX_REQUEST_BYTES - 2));
        assert_eq!(encode_request(&boundary).unwrap().len(), MAX_REQUEST_BYTES);
        let over = Value::String("x".repeat(MAX_REQUEST_BYTES - 1));
        assert!(
            encode_request(&over)
                .unwrap_err()
                .to_string()
                .contains("exceeds")
        );
        let escaped = Value::String("\n".repeat(MAX_REQUEST_BYTES / 2));
        assert!(
            encode_request(&escaped).is_err(),
            "wire bytes, not text bytes, set the bound"
        );
    }

    #[tokio::test]
    async fn canceling_receive_preserves_a_partial_frame() {
        let fixture = Fixture::new(
            "printf '{\"step\":'\nIFS= read -r ignored\nprintf '1}\\n'\nIFS= read -r ignored\n",
        );
        let mut actor = fixture.spawn().await;
        assert!(
            timeout(Duration::from_millis(100), actor.receive())
                .await
                .is_err()
        );
        assert!(!actor.frame.is_empty());
        actor
            .send(&serde_json::json!({"continue":true}))
            .await
            .unwrap();
        assert_eq!(received(&mut actor).await.unwrap()["step"], 1);
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn canceling_a_partial_send_poisoned_connection_is_never_reused() {
        let fixture = Fixture::new("printf '{\"ready\":true}\\n'\nsleep 60\n");
        let mut actor = fixture.spawn().await;
        received(&mut actor).await.unwrap();
        assert!(
            timeout(
                Duration::from_millis(100),
                actor.send(&Value::String("x".repeat(1024 * 1024)))
            )
            .await
            .is_err()
        );
        assert!(
            actor
                .send(&Value::Null)
                .await
                .unwrap_err()
                .to_string()
                .contains("no longer usable")
        );
        drop(actor);
        cleaned(fixture.runtime.path()).await;
    }

    #[tokio::test]
    async fn closed_stdin_is_a_transport_error_not_a_hang() {
        let fixture = Fixture::new("exec 0<&-\nprintf '{\"closed\":true}\\n'\nsleep 60\n");
        let mut actor = fixture.spawn().await;
        received(&mut actor).await.unwrap();
        // Another concurrently forked test can briefly inherit the pipe's
        // read end before exec closes it. Exceed pipe capacity so that this
        // still observes EPIPE rather than a spuriously successful small write.
        let value = Value::String("x".repeat(1024 * 1024));
        let error = timeout(TEST_TIMEOUT, actor.send(&value))
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            error.to_string().contains("writing bridge request failed"),
            "{error}"
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stderr_flood_is_discarded_without_blocking_stdout() {
        let fixture = Fixture::new(
            "i=0\nwhile [ \"$i\" -lt 32768 ]; do printf 'stderr-is-not-a-protocol-or-a-log-to-copy-into-errors\\n' >&2; i=$((i+1)); done\nprintf '{\"ready\":true}\\n'\nIFS= read -r ignored\n",
        );
        let mut actor = fixture.spawn().await;
        assert_eq!(received(&mut actor).await.unwrap()["ready"], true);
        actor.shutdown().await.unwrap();
    }

    fn process_tree(exit_leader: bool) -> Fixture {
        let end = if exit_leader {
            "exit 0"
        } else {
            "IFS= read -r ignored"
        };
        Fixture::new(&format!(
            r#"/bin/sh -c 'sleep 60 & printf "%s\n" "$!" > "$BRUH_SDK_WORKDIR/grandchild.pid"; wait' &
child=$!
while [ ! -s "$BRUH_SDK_WORKDIR/grandchild.pid" ]; do sleep 0.01; done
IFS= read -r grandchild < "$BRUH_SDK_WORKDIR/grandchild.pid"
printf '{{"leader":%s,"child":%s,"grandchild":%s}}\n' "$$" "$child" "$grandchild"
{end}
"#
        ))
    }

    fn pids(value: &Value) -> Vec<u32> {
        ["leader", "child", "grandchild"]
            .into_iter()
            .map(|name| value[name].as_u64().unwrap() as u32)
            .collect()
    }

    #[tokio::test]
    async fn canceling_actor_owner_kills_the_entire_process_group_and_cleans_files() {
        let fixture = process_tree(false);
        let mut actor = fixture.spawn().await;
        let pids = pids(&received(&mut actor).await.unwrap());
        assert!(pids.iter().copied().all(running));
        let task = tokio::spawn(async move {
            let _ = actor.receive().await;
        });
        task.abort();
        let _ = task.await;
        stopped(&pids).await;
        cleaned(fixture.runtime.path()).await;
        // The leader, unlike adopted descendants, must actually be reaped.
        assert_eq!(unsafe { libc::kill(pids[0] as i32, 0) }, -1);
    }

    #[tokio::test]
    async fn liveness_observes_process_loss_without_another_protocol_read() {
        let fixture = Fixture::new("printf '{\"ready\":true}\\n'\nIFS= read -r ignored\nexit 0\n");
        let mut actor = fixture.spawn().await;
        received(&mut actor).await.unwrap();
        assert!(actor.is_alive());
        actor.send(&Value::Null).await.unwrap();
        timeout(TEST_TIMEOUT, async {
            while actor.is_alive() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("supervisor did not observe bridge exit");
        assert!(!actor.is_alive());
        actor.shutdown().await.unwrap();
        assert!(!actor.is_alive());
    }

    #[tokio::test]
    async fn leader_exit_kills_descendants_even_when_they_hold_stdout_open() {
        let fixture = process_tree(true);
        let mut actor = fixture.spawn().await;
        let pids = pids(&received(&mut actor).await.unwrap());
        assert!(
            received(&mut actor)
                .await
                .unwrap_err()
                .to_string()
                .contains("stdout closed")
        );
        actor.shutdown().await.unwrap();
        stopped(&pids).await;
        assert!(
            std::fs::read_dir(fixture.runtime.path())
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn drop_after_runtime_teardown_still_reaps_and_cleans_the_directory() {
        let fixture = process_tree(false);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (actor, pids) = runtime.block_on(async {
            let mut actor = fixture.spawn().await;
            let pids = pids(&received(&mut actor).await.unwrap());
            (actor, pids)
        });
        drop(runtime);
        drop(actor);
        let deadline = std::time::Instant::now() + TEST_TIMEOUT;
        loop {
            let empty = std::fs::read_dir(fixture.runtime.path())
                .unwrap()
                .next()
                .is_none();
            if empty && !pids.iter().copied().any(running) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "runtime teardown leaked an actor"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(unsafe { libc::kill(pids[0] as i32, 0) }, -1);
    }

    #[tokio::test]
    async fn failed_spawn_removes_its_private_directory() {
        let fixture = Fixture::new("exit 0\n");
        let error = Actor::spawn(
            Path::new("/no/such/sdk-node"),
            &fixture.bridge,
            fixture.runtime.path(),
            fixture.runtime.path(),
            None,
            crate::gateway::Gateway::default().route(None),
            None,
        )
        .await;
        assert!(error.is_err());
        assert!(
            std::fs::read_dir(fixture.runtime.path())
                .unwrap()
                .next()
                .is_none()
        );
    }
}
