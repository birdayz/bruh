use async_trait::async_trait;
use serde::Deserialize;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::tool::{
    Async, Command, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut,
    ToolPresentation, ToolRenderer,
};

const MAX_BYTES: usize = 60_000;
/// Output beyond the model-facing cap is kept in a file rather than discarded,
/// so a long build log can be read afterwards instead of rerun. The file is on
/// the controller even when the routed `bash` ran on another computer.
const SPILL: super::spill::Spill<'static> = super::spill::Spill::BASH;
/// How long a direct call waits before the command becomes a background task.
const FOREGROUND_WAIT: Duration = crate::tool::FOREGROUND_WAIT;

#[cfg(not(test))]
fn foreground_wait() -> Duration {
    FOREGROUND_WAIT
}

/// Tests that need a command moved to the background without waiting two
/// minutes set this in a test process of their own.
#[cfg(test)]
pub(crate) const FOREGROUND_WAIT_ENV: &str = "BRUH_TEST_FOREGROUND_WAIT_MS";

#[cfg(test)]
fn foreground_wait() -> Duration {
    std::env::var(FOREGROUND_WAIT_ENV)
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map_or(FOREGROUND_WAIT, Duration::from_millis)
}
/// After the shell exits, how long what it started may keep its output open
/// before the call returns without it. Whatever holds it is left running.
const EXIT_DRAIN: Duration = Duration::from_secs(2);
/// After a timeout kills the group, how long its pipes get to close. They
/// close at once unless something that left the group still holds them.
const TIMEOUT_DRAIN: Duration = Duration::from_secs(2);
const PATH_DETECTION_TIMEOUT: Duration = Duration::from_secs(5);
const DETECTED_PATH_ENV: &str = "BRUH_DETECTED_PATH";

#[derive(Deserialize)]
struct Args {
    command: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// Injected into the schema by the host, not written here.
    #[serde(default)]
    background: bool,
    #[serde(default)]
    service: bool,
    #[serde(default)]
    detach: bool,
    #[serde(default)]
    sudo: bool,
}

/// Read PATH out of `env` output, ignoring anything an interactive startup file
/// printed before it. The last match is the one from `env` if startup chatter
/// happened to look like an assignment too.
fn path_from_env(out: &[u8]) -> Option<OsString> {
    let value = out
        .split(|byte| *byte == b'\n')
        .rev()
        .find_map(|line| line.strip_prefix(b"PATH="))?;
    if value.is_empty() {
        return None;
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(OsString::from_vec(value.to_vec()))
    }
    #[cfg(not(unix))]
    {
        Some(OsString::from(String::from_utf8(value.to_vec()).ok()?))
    }
}

/// Ask one shell for the environment it gives an interactive login session.
async fn path_from_shell(shell: &Path, timeout: Duration) -> Option<OsString> {
    let mut cmd = tokio::process::Command::new(shell);
    cmd.arg("-ilc")
        .arg("env")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Its startup files may hang or start things; a timeout reaches them all.
    crate::process::isolate(&mut cmd);

    let child = cmd.spawn().ok()?;
    let group = crate::process::Group::adopt(child.id());
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    group.release();
    out.status.success().then(|| path_from_env(&out.stdout))?
}

/// The PATH an interactive session of the user's chosen shell would have.
///
/// Detection is best-effort: a missing or broken shell falls back to the PATH
/// bruh inherited. The shell is queried only for `env`; tool calls still use
/// bash.
pub async fn detect_user_path() -> Option<OsString> {
    let inherited = std::env::var_os("PATH");
    let Some(shell) = std::env::var_os("SHELL").filter(|shell| !shell.is_empty()) else {
        return inherited;
    };
    path_from_shell(Path::new(&shell), PATH_DETECTION_TIMEOUT)
        .await
        .or(inherited)
}

#[derive(Clone)]
enum ToolPath {
    Fixed(Option<OsString>),
    UserShell(Arc<tokio::sync::OnceCell<Option<OsString>>>),
}

impl ToolPath {
    async fn get(&self) -> Option<OsString> {
        match self {
            ToolPath::Fixed(path) => path.clone(),
            ToolPath::UserShell(path) => path.get_or_init(detect_user_path).await.clone(),
        }
    }
}

#[derive(Clone)]
pub struct Bash {
    elevation: Option<Elevation>,
    elevation_lock: Arc<tokio::sync::Semaphore>,
    path: ToolPath,
}

impl Default for Bash {
    fn default() -> Self {
        Self {
            elevation: None,
            elevation_lock: Arc::new(tokio::sync::Semaphore::new(1)),
            path: ToolPath::Fixed(std::env::var_os("PATH")),
        }
    }
}

/// A native program that authenticates and executes one command as root.
///
/// The frontend chooses this once, before the tool schema is advertised. Core
/// only invokes it; authentication remains entirely inside the OS facility.
#[derive(Clone)]
pub struct Elevation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub shell: PathBuf,
}

/// A path as one shell word.
///
/// Single quotes, because inside them a shell honours nothing but the closing
/// quote — and the only thing to handle is a single quote in the path itself.
fn quoted(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// Shell source restoring the captured journal and scratch environment after
/// login files or an elevation broker may have replaced it.
///
/// [`SESSION_ENV`]: crate::process::SESSION_ENV
fn exported(journal: &crate::process::Journal) -> String {
    [
        (crate::process::SESSION_ENV, journal.path()),
        (crate::process::SCRATCH_ENV, journal.scratchpad()),
    ]
    .into_iter()
    .map(|(name, path)| match path {
        Some(path) => format!("export {name}={}\n", quoted(path)),
        None => format!("unset {name}\n"),
    })
    .collect()
}

/// How many of the command's own top-level commands the pipeline watch
/// inspects before it removes itself. A DEBUG trap costs bash several times a
/// plain command, so a tight loop in the command's top level would otherwise
/// run slower; the last pipeline is still checked when the shell exits.
const PIPE_WATCH_COMMANDS: u32 = 1000;

/// Shell source that records a pipeline stage killed by a signal, which bash
/// otherwise keeps to itself: without `pipefail` a pipeline's status, and
/// `$?`, are its last command's, so `./crashes | tail` succeeds and prints
/// nothing about the crash. Each record is a line
/// `<stage> <stages> <status> <signal name>`, appended to `log`.
///
/// It reads `PIPESTATUS` in a DEBUG trap (before each top-level command, for
/// the pipeline that just ended) and an EXIT trap (for the last one). The traps
/// preserve `$?`, `PIPESTATUS` and `$_`, always return 0 (a DEBUG trap that
/// fails skips the command under `extdebug`), use only `__bruh_` names (a
/// `local` cannot shadow a readonly variable of the same name, and failing
/// would stop a `set -e` command), and send their own xtrace to /dev/null.
/// The DEBUG trap disarms itself if stderr cannot be redirected. Log writes
/// happen in a subshell so a fatal write signal (for example SIGXFSZ) cannot
/// kill bash.
/// They record only in the shell that installed them, so a subshell that
/// inherits the DEBUG trap (`set -T`) and outlives the call writes nothing.
/// A trap that login files already set is left alone. SIGPIPE is the normal
/// end of a producer whose reader stopped (`| head`) and is not recorded;
/// under `pipefail` the status already shows the failure and nothing is.
/// Skip the recorder if `FUNCNEST` is set: it would add a function frame.
/// Bash before 4.0 (macOS's /bin/bash is 3.2) has no `BASHPID`, and before
/// 4.2 cannot read its traps from a command substitution, so there it
/// installs nothing.
fn pipe_watch(log: &Path) -> String {
    format!(
        r#"__bruh_u=$_
if (( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 402 )) && [[ -n "${{BASHPID:-}}" ]]; then
__bruh_n=0
__bruh_pid=$BASHPID
__bruh_pipes() {{
  local __bruh_i __bruh_v __bruh_c=${{#__bruh_s[@]}}
  [[ -n "${{BASHPID:-}}" && "${{BASHPID:-}}" == "$__bruh_pid" && ! -o pipefail ]] || return 0
  for (( __bruh_i = 1; __bruh_i + 1 < __bruh_c; __bruh_i++ )); do
    __bruh_v=${{__bruh_s[__bruh_i]}}
    if (( __bruh_v > 128 && __bruh_v <= 192 && __bruh_v != 141 )); then
      ( builtin printf '%d %d %d %s\n' "$__bruh_i" "$((__bruh_c - 1))" "$__bruh_v" "$(builtin kill -l "$((__bruh_v - 128))" 2>/dev/null)" >>{log} ) || :
    fi
  done
  return 0
}}
[[ -n "$(trap -p DEBUG)" ]] || trap '{{ __bruh_s=("$_" "${{PIPESTATUS[@]}}"); (( ${{#__bruh_s[@]}} == 2 )) || [[ -n "${{FUNCNEST:-}}" ]] || __bruh_pipes; (( ++__bruh_n < {limit} )) || trap - DEBUG; : "${{__bruh_s[0]}}"; }} 2>/dev/null || {{ __bruh_last=$_; builtin trap - DEBUG; : "$__bruh_last"; }}' DEBUG
[[ -n "$(trap -p EXIT)" ]] || trap '{{ __bruh_s=("$_" "${{PIPESTATUS[@]}}"); (( ${{#__bruh_s[@]}} == 2 )) || [[ -n "${{FUNCNEST:-}}" ]] || __bruh_pipes; }} 2>/dev/null || :' EXIT
fi
: "$__bruh_u"
"#,
        log = quoted(log),
        limit = PIPE_WATCH_COMMANDS,
    )
}

/// The first words of the note [`pipe_note`] writes, which the script SDK
/// also recognises (it keeps the note when it reads spilled output back).
const PIPE_NOTE_START: &str = "(a command in a pipeline ended with a signal's status: ";

/// How many distinct records the note names; the rest are counted.
const PIPE_NOTE_ITEMS: usize = 3;

/// The note for what [`pipe_watch`] recorded, or `None` when no stage was
/// killed. A loop can record one stage several times; each is said once.
fn pipe_note(records: &str) -> Option<String> {
    let mut seen: Vec<String> = Vec::new();
    for line in records.lines() {
        let mut parts = line.split_whitespace();
        let (Some(stage), Some(stages), Some(status)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(stage), Ok(stages), Ok(status)) = (
            stage.parse::<u32>(),
            stages.parse::<u32>(),
            status.parse::<u32>(),
        ) else {
            continue;
        };
        // A name is what `kill -l` prints; anything else (a shell function
        // named kill, say) is not trusted to be short.
        let signal = match parts.next() {
            Some(name) if name.len() <= 8 && name.bytes().all(|b| b.is_ascii_alphanumeric()) => {
                format!("SIG{name}")
            }
            _ => format!("signal {}", status.saturating_sub(128)),
        };
        let what = format!("command {stage} of {stages}, status {status} ({signal})");
        if !seen.contains(&what) {
            seen.push(what);
        }
    }
    if seen.is_empty() {
        return None;
    }
    // Bounded, so the note adds at most a few hundred bytes to the output cap.
    if seen.len() > PIPE_NOTE_ITEMS {
        let more = seen.len() - PIPE_NOTE_ITEMS;
        seen.truncate(PIPE_NOTE_ITEMS);
        seen.push(format!("and {more} more"));
    }
    Some(format!(
        "{PIPE_NOTE_START}{}. Status 128+N is how bash reports death by signal N. A \
         pipeline's exit status, and $?, are its last command's, so this does not show in them)",
        seen.join("; ")
    ))
}

/// What the shell recorded, read through the descriptor bruh created rather
/// than the path, and bounded: the shell writes a few bytes per record.
fn read_pipe_log(log: tempfile::NamedTempFile) -> String {
    use std::io::{Read, Seek};
    let mut file = log.as_file();
    let mut records = String::new();
    if file.rewind().is_ok() {
        let _ = file.take(64 * 1024).read_to_string(&mut records);
    }
    records
}

impl Bash {
    pub fn with_elevation(elevation: Elevation) -> Self {
        Self {
            elevation: Some(elevation),
            elevation_lock: Arc::new(tokio::sync::Semaphore::new(1)),
            path: ToolPath::Fixed(std::env::var_os("PATH")),
        }
    }

    /// Use this PATH for ordinary commands after bash has read its login files.
    pub fn with_path(mut self, path: Option<OsString>) -> Self {
        self.path = ToolPath::Fixed(path);
        self
    }

    /// Discover the user's interactive-login PATH on the first ordinary bash
    /// call. Every clone shares the answer, so startup does not pay for shell
    /// initialization and a parallel first batch still runs it only once.
    pub fn with_lazy_user_path(mut self) -> Self {
        self.path = ToolPath::UserShell(Arc::new(tokio::sync::OnceCell::new()));
        self
    }

    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "bash".into(),
            description:
                "Run a shell command in the working directory and return its combined output. \
         Use this for searching (rg, find), building, running tests, and git."
                    .into(),
            parameters: {
                let mut properties = serde_json::json!({
                    "command": { "type": "string", "description": "Shell command to run." },
                    "timeout_ms": { "type": "integer", "description": "When to stop the command, in milliseconds. Omitted, there is no command deadline. A script awaits the result; a direct tool call hands back a background receipt after 2 minutes. Given, the command is stopped at that time and its output so far returned. A command that exits while something it started (a server, a daemon) still holds its output returns at once and leaves that running." },
                    "service": { "type": "boolean", "description": "Local Unix only. Run a session-owned service in the foreground of its shell. Requires background: true; incompatible with detach or sudo. The service is inspectable and cancellable, but one-shot runs do not wait for it to exit." }
                });
                if cfg!(unix) {
                    properties["detach"] = serde_json::json!({
                        "type": "boolean",
                        "description": "Only for a service the user wants to outlive bruh. Local Unix only. Start in a separate OS session and return the process group ID, not a task ID. Output goes to the null device unless redirected in the command. Verify readiness separately. Incompatible with background: true, timeout_ms or sudo: true."
                    });
                }
                if self.elevation.is_some() {
                    properties["sudo"] = serde_json::json!({
                        "type": "boolean",
                        "description": "Run the entire command as root using the host's native authentication UI. Foreground only."
                    });
                }
                serde_json::json!({
                    "type": "object",
                    "properties": properties,
                    "required": ["command"],
                    "additionalProperties": false
                })
            },
            asyncness: Async::Sometimes,
            concurrency: Concurrency::Parallel,
        }
    }
}

#[async_trait]
impl Tool for Bash {
    fn renderer(&self) -> Option<&dyn ToolRenderer> {
        Some(self)
    }

    fn process(&self) -> Option<&dyn crate::process_run::Runner> {
        Some(self)
    }

    /// A supervised local command with a durable spool can be reattached by
    /// direct call id or, on Linux, nested job key ([`crate::spool`]). A wrapper
    /// that routes the call elsewhere does not forward this.
    fn effect(&self) -> crate::tool::Effect {
        if cfg!(unix) {
            crate::tool::Effect::Detached
        } else {
            crate::tool::Effect::Effectful
        }
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut {
        let args: Args = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolOut::err(format!("bad arguments: {e}")),
        };

        if args.service && (!args.background || args.detach || args.sudo) {
            return ToolOut::err(
                "service requires background: true and cannot be combined with detach or sudo",
            );
        }
        if args.detach {
            if !cfg!(unix) {
                return ToolOut::err("detached launch is only supported on Unix");
            }
            if args.background || args.timeout_ms.is_some() || args.sudo {
                return ToolOut::err(
                    "detach cannot be combined with background, timeout_ms or sudo",
                );
            }
        }
        if args.sudo && args.background {
            return ToolOut::err("sudo commands cannot run in the background");
        }
        let elevation = if args.sudo {
            match self.elevation.clone() {
                Some(elevation) => Some(elevation),
                None => return ToolOut::err("sudo is not available in this frontend"),
            }
        } else {
            None
        };
        let elevation_lock = args
            .sudo
            .then(|| self.elevation_lock.clone().acquire_owned());
        let command = args.command;
        let detach = args.detach;
        let path = self.path.clone();
        let cwd = ctx.cwd.clone();
        // No deadline unless the model asked for one: a long command is moved
        // to the background, never stopped by a clock it did not set.
        let timeout = args.timeout_ms.map(Duration::from_millis);

        let elevated = args.sudo;
        let background = args.background;
        // Read here: the work may be polled outside the scope that set it.
        let withheld = crate::task::output::withheld();
        // Owns everything it touches, so the runtime can hold it after `run`
        // has returned. The process `Group` guard lives in here rather than outside it:
        // dropping this future is what cancellation *is*, and the guard is the
        // only thing that runs afterwards.
        let work = async move {
            // Authentication UIs are singular. Even if the provider asks for two
            // elevated calls together, never race two desktop prompts.
            let elevation_permit = match elevation_lock {
                Some(lock) => match lock.await {
                    Ok(permit) => Some(permit),
                    Err(_) => return Done::err("sudo coordinator is unavailable"),
                },
                None => None,
            };

            // Elevated calls deliberately use root's login PATH. Resolve the
            // user's shell only for an ordinary call, and only once across every
            // clone and parallel invocation.
            let path = if elevation.is_none() {
                path.get().await
            } else {
                None
            };
            // The snapshots and descriptions run git with the same PATH as the command's.
            let describe_path = path.clone();
            // The agent whose call this is, read where the command starts, as
            // its process scope is.
            let journal = crate::process::Journal::current();
            let scratchpad = journal.scratchpad().map(Path::to_path_buf);
            // Where the command's supervisor keeps its state (see
            // `crate::spool`), and what an earlier run of this very call left
            // there: a call cut off by a restart is reattached, not run again.
            // Sudo and detached launches have no supervisor, so a spool of
            // theirs only ever says "cut off".
            let supervised = cfg!(unix) && !detach && elevation.is_none();
            //
            // A direct background task has its own spool keyed by the call:
            // the call's spool is collected once its receipt is journaled.
            // A nested job key selects the same spool in either wait mode
            // (docs/specs/lifecycle.md).
            let spool = if background {
                crate::spool::Spool::for_task(&journal)
            } else {
                crate::spool::Spool::for_call(&journal)
            };
            // A call whose output is withheld (it runs with secrets in its
            // command) keeps none: a later bruh could not check what an earlier
            // run wrote, so a restart answers it as lost (docs/specs/secrets.md).
            let mut spool = if cfg!(unix) && !withheld {
                spool.filter(|spool| supervised || spool.durable())
            } else {
                None
            };
            let found = match &spool {
                Some(spool) if spool.durable() => spool.found(),
                _ => crate::spool::Found::Fresh,
            };
            if journal.reattach_only() && matches!(found, crate::spool::Found::Fresh) {
                return Done::err("the command's spool is missing; the command was not restarted");
            }
            let prepared = match (&found, &spool) {
                (crate::spool::Found::Fresh, Some(spool)) => Some(spool.prepare()),
                _ => None,
            };
            match prepared {
                Some(Err(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Done::err("this call is already being run");
                }
                // A call whose journal records it as started, with no spool,
                // is one recovery runs again: so it must never have run.
                Some(Err(e)) if spool.as_ref().is_some_and(crate::spool::Spool::durable) => {
                    let dir = spool.as_ref().map(|spool| spool.dir().display().to_string());
                    return Done::err(format!(
                        "the command was not run: its spool {} could not be created ({e}). \
                         Without it a restart could not tell whether it ran, and would run it again.",
                        dir.unwrap_or_default()
                    ));
                }
                // A temporary spool only saves output: without one the
                // command runs as it always did.
                Some(Err(_)) => spool = None,
                _ => {}
            }
            match (&found, &spool) {
                (crate::spool::Found::CutOff, Some(spool)) => return cut_off(spool.dir()),
                (crate::spool::Found::Exited(_) | crate::spool::Found::Alive(_), Some(spool))
                    if !supervised =>
                {
                    return cut_off(spool.dir());
                }
                _ => {}
            }
            let mut pipe_log = None;
            // What the repository looked like before a command whose git can
            // commit or push. A reattached run has no before: its summary
            // lines say what it made.
            let mut git_watch = None;
            let mut done = if let (Some(spool), Some(pgid)) = (
                &spool,
                match found {
                    crate::spool::Found::Exited(_) if supervised => Some(None),
                    crate::spool::Found::Alive(pgid) if supervised => Some(Some(pgid)),
                    _ => None,
                },
            ) {
                // An earlier run of this call is finished, or still running:
                // read its result, waiting for it if need be.
                let group = crate::process::Group::adopt_detached(
                    pgid.and_then(|pgid| u32::try_from(pgid).ok()),
                );
                let (stdout, stderr) = match (
                    spool.tail("stdout", pgid, false),
                    spool.tail("stderr", pgid, false),
                ) {
                    (Ok(stdout), Ok(stderr)) => (stdout, stderr),
                    (Err(e), _) | (_, Err(e)) => {
                        return Done::err(format!("reading the earlier run's output failed: {e}"));
                    }
                };
                run_bounded(
                    Waiter::Adopted {
                        pgid,
                        dir: spool.dir().to_path_buf(),
                    },
                    group,
                    Some(stdout),
                    Some(stderr),
                    timeout,
                    scratchpad,
                    super::spill::MAX_SPILL_BYTES,
                    Some(&command),
                )
                .await
            } else {
                let spooled = spool.as_ref().filter(|_| supervised);
                git_watch = super::commit::watch(&command, |script, left| {
                    run_git_script(script, &cwd, describe_path.clone(), left)
                })
                .await;
                // Where the shell records pipeline stages killed by a signal. Without
                // a temporary file the command runs unwatched rather than not at all.
                // Elevated commands are not watched: root may not append to a file
                // the user owns in a sticky temporary directory (protected_regular).
                // Detached commands have no result reader and outlive the log file.
                pipe_log = if !detach && elevation.is_none() {
                    tempfile::Builder::new()
                        .prefix("bruh-pipes-")
                        .tempfile()
                        .ok()
                } else {
                    None
                };
                let watch = pipe_log
                    .as_ref()
                    .map(|log| pipe_watch(log.path()))
                    .unwrap_or_default();

                // bash rather than /bin/sh: the model writes bashisms, and the tool
                // is called bash. For elevation the native broker starts that same
                // shell; no password or PAM conversation passes through bruh.
                let source;
                let mut cmd = if let Some(elevation) = elevation {
                    // The command stays in the arguments here, unlike below:
                    // the authentication prompt shows what the broker is
                    // asked to run, and the user must see what they approve.
                    //
                    // The shell changes directory itself rather than trusting the
                    // broker to preserve it. pkexec resets the child's working
                    // directory to the target user's home, and the option that
                    // stops it — `--keep-cwd` — only exists in polkit 0.118 and
                    // later. On an older one it is read as the *program name* and
                    // every elevated command dies with "Cannot run program
                    // --keep-cwd: No such file or directory", which is a confusing
                    // way to learn about a version skew. Measured on Ubuntu 22.04
                    // (polkit 0.105), where it cost a benchmark task.
                    //
                    // The journal is set by the shell for the same reason: pkexec
                    // resets the environment it was given.
                    source = Stdio::null();
                    let mut cmd = tokio::process::Command::new(elevation.program);
                    cmd.args(elevation.args)
                        .arg(elevation.shell)
                        .arg("-lc")
                        .arg(format!(
                            "{}cd {} && {command}",
                            exported(&journal),
                            quoted(&cwd)
                        ));
                    cmd
                } else {
                    let mut cmd = bash_script_command(spooled.map(|spool| spool.dir()));
                    let restore_path = if let Some(path) = path {
                        // `-l` may read bash profiles that replace the environment
                        // inherited from the user's actual shell. Restore the
                        // detected value afterwards without interpolating it into
                        // shell source (PATH may contain shell metacharacters).
                        cmd.env(DETECTED_PATH_ENV, path);
                        format!("export PATH=\"${DETECTED_PATH_ENV}\"\nunset {DETECTED_PATH_ENV}\n")
                    } else {
                        String::new()
                    };
                    let body = format!("{restore_path}{}{watch}{command}", exported(&journal));
                    let script = match spooled {
                        Some(spool) => supervised_script(&body, spool.dir()),
                        None if pipe_log.is_some() => watched_script(&body),
                        None => body,
                    };
                    source = match super::bash_source::script_source(&script) {
                        Ok(source) => source,
                        Err(e) => return Done::err(format!("preparing bash script failed: {e}")),
                    };
                    cmd
                };
                journal.apply(&mut cmd);
                // An elevated command's broker is its own launcher.
                if !elevated {
                    cmd = shell_launcher(&cmd, spooled.map(|spool| spool.dir()));
                }
                cmd.stdin(source);
                cmd.current_dir(&cwd);
                // The OOM killer's first choice, before bruh: a command that
                // runs out of memory must not take the session with it. A
                // supervised command's shell sets that itself (see
                // `shell_launcher`), and is spawned without a fork.
                if spooled.is_none() {
                    crate::process::oom::prefer(&mut cmd);
                }
                #[cfg(unix)]
                if detach {
                    return launch_detached(cmd);
                }
                // The supervisor's own streams are nothing: the command's go to
                // the spool, which outlives the pipes.
                if spooled.is_some() {
                    cmd.stdout(Stdio::null()).stderr(Stdio::null());
                } else {
                    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                }
                // Its own group, so a timeout, a cancellation or its owner's
                // shutdown can reach whatever it started rather than just the
                // shell. Signalling the shell alone leaves the interesting half
                // running: `bash -lc "cargo build"` exits the moment it is killed
                // and `cargo` does not notice.
                #[cfg(unix)]
                cmd.process_group(0);

                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => return Done::err(format!("spawn failed: {e}")),
                };

                // Captured before `child.wait()` / pipe tasks run: the pid outlives
                // the `Child`, so there is still something to signal. The guard
                // lives in this future: dropping it is what cancellation is.
                if let Some(spool) = spooled {
                    let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
                    // Detached only when a later bruh could reattach it: a
                    // temporary spool goes with this process, so its command
                    // must too rather than run on orphaned.
                    let group = if spool.durable() {
                        crate::process::Group::adopt_detached(child.id())
                    } else {
                        crate::process::Group::adopt(child.id())
                    };
                    let (stdout, stderr) = match (
                        spool.tail("stdout", pgid, true),
                        spool.tail("stderr", pgid, true),
                    ) {
                        (Ok(stdout), Ok(stderr)) => (stdout, stderr),
                        (Err(e), _) | (_, Err(e)) => {
                            return Done::err(format!("reading the output failed: {e}"));
                        }
                    };
                    run_bounded(
                        Waiter::Child(child),
                        group,
                        Some(stdout),
                        Some(stderr),
                        timeout,
                        scratchpad,
                        super::spill::MAX_SPILL_BYTES,
                        Some(&command),
                    )
                    .await
                } else {
                    let group = crate::process::Group::adopt(child.id());
                    let stdout = child.stdout.take();
                    let stderr = child.stderr.take();
                    run_bounded(
                        if elevated {
                            Waiter::Broker(child)
                        } else {
                            Waiter::Child(child)
                        },
                        group,
                        stdout,
                        stderr,
                        timeout,
                        scratchpad,
                        super::spill::MAX_SPILL_BYTES,
                        Some(&command),
                    )
                    .await
                }
            };
            // First, so no truncation of the output can hide it.
            let records = match pipe_log {
                Some(log) => tokio::task::spawn_blocking(move || read_pipe_log(log))
                    .await
                    .unwrap_or_default(),
                None => String::new(),
            };
            if let Some(note) = pipe_note(&records) {
                done.text = format!("{note}\n{}", done.text);
            }
            if elevated && done.is_error {
                // The elevation broker can fail before the shell starts, with
                // a status no different from the shell's.
                done = done.without_shell_result();
            }
            // Describing runs as the user; the sudo lock is for the next.
            drop(elevation_permit);
            let git = super::commit::describe(git_watch, &command, &done.text, |script, left| {
                run_git_script(script, &cwd, describe_path.clone(), left)
            })
            .await;
            done.with_commits(git.commits).with_pushes(git.pushes)
        };

        let mut out = if args.background {
            ToolOut::deferred(work)
        } else if args.sudo {
            // Native authentication is deliberately non-detachable.
            ToolOut::Done(work.await)
        } else if !detach && args.timeout_ms.is_none() {
            ToolOut::foreground_yielding(work, foreground_wait())
        } else {
            ToolOut::foreground(work)
        };
        if let ToolOut::Deferred(pending) = &mut out {
            pending.supervised = crate::spool::NESTED_RECOVERY && !detach && !withheld;
        }
        out
    }
}

/// The `sh` script that execs its arguments with the script source, arriving on
/// stdin (see [`super::bash_source::script_source`]), moved to fd 9 for
/// [`READ_COMMAND`] and stdin at `/dev/null` before Bash loads any startup file. [`crate::spool::SUPERVISOR`] does the same for a supervised command.
const SOURCE_TO_FD9: &str = r#"exec "$@" 9<&0 </dev/null"#;

/// Read the script source via a dedicated descriptor, not stdin. A NUL
/// terminator distinguishes a complete script (including trailing newlines)
/// from a descriptor closed or redirected by Bash's startup files. Nothing
/// follows the script in the eval: a here-document it leaves open would take it
/// in, and a trailing `&&` or `|` would run it.
const READ_COMMAND: &str = r#"if ! IFS= builtin read -r -d '' __bruh_source <&9; then
    builtin printf '%s\n' 'bruh: could not read the Bash script from fd 9' >&2
    exit 125
fi
exec 9<&-
set --
builtin eval 'builtin unset __bruh_source
'"$__bruh_source""#;

/// `eval` replaces `PIPESTATUS` with its own status before an EXIT trap sees it,
/// so a watched shell without a supervisor runs its script in a subshell, as
/// [`supervised_script`] does, and [`pipe_watch`] checks the last pipeline as
/// that ends. Not by an `exit` appended to the script: in a login shell it runs
/// `~/.bash_logout`, which replaces `PIPESTATUS` too.
fn watched_script(body: &str) -> String {
    // Two newlines: a last backslash continues into the first.
    format!("(\n{body}\n\n)")
}

fn bash_script_command(spool: Option<&Path>) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("bash");
    cmd.args(["-lc", READ_COMMAND]);
    if let Some(dir) = spool {
        // Recovery identifies the live group by its spool path in argv.
        cmd.arg("bash").arg(dir);
    }
    cmd
}

/// What a read-only git script printed in `cwd` within `left`, for
/// [`super::commit::watch`] (the snapshot before a command) and
/// [`super::commit::describe`] (the snapshot after it, each commit's
/// description and each push's range): `None` when it failed, ran out of time or
/// printed more than [`super::commit::MAX_SHOW_BYTES`]. Its whole process
/// group is stopped then, or when this is dropped.
async fn run_git_script(
    script: String,
    cwd: &Path,
    path: Option<std::ffi::OsString>,
    left: Duration,
) -> Option<String> {
    // On stdin, not in the arguments, and moved away before Bash starts so
    // that `BASH_ENV` cannot consume it.
    let request = crate::process_run::Request {
        file: "/bin/sh".into(),
        args: [
            "-c",
            SOURCE_TO_FD9,
            "bruh-launcher",
            "bash",
            "-c",
            READ_COMMAND,
        ]
        .map(String::from)
        .to_vec(),
        cwd: None,
        env: None,
        input: Some(super::bash_source::source_bytes(&script).ok()?),
        timeout: Some(left),
        kill_signal: libc::SIGTERM,
        max_buffer: super::commit::MAX_SHOW_BYTES,
    };
    let out = crate::process_run::run(request, cwd, path).await;
    out.success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// An explicit detached launch owns no process or output pipes after spawn.
#[cfg(unix)]
fn launch_detached(mut cmd: tokio::process::Command) -> Done {
    if crate::process::Scope::root().is_closed() || crate::process::Scope::current().is_closed() {
        return Done::err("detached launch refused: the session is shutting down");
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: this runs in the child before exec and only calls setsid and,
    // on error, reads errno. The new session also gets its own process group
    // and no controlling terminal.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let pgid = match cmd.spawn() {
        Ok(child) => child.id().expect("a newly spawned child has a pid"),
        Err(e) => return Done::err(format!("detached spawn failed: {e}")),
    };
    Done::ok(format!(
        "Started in detached process group {pgid}; bruh does not monitor or stop it. \
         Verify readiness separately. To stop it, use kill -- -{pgid}."
    ))
    .with_value(serde_json::json!({ "pgid": pgid }))
}

/// Where a command's output comes from: a pipe, or a supervised command's
/// spool file ([`crate::spool::Tail`]).
trait Reader: AsyncRead + Unpin + Send + Sized + 'static {
    /// The shell is gone but something it started still writes here. Keep
    /// reading a pipe into nothing, so that a write does not fail on a closed
    /// pipe and take it down; a file takes writes whatever happens.
    fn abandon(mut self) {
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut self, &mut tokio::io::sink()).await;
        });
    }

    /// Once the shell is gone, whether what is still to come is only bruh's
    /// own copying and reading of the output, not something the command left
    /// running.
    fn still_copying(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
        None
    }
}

impl Reader for tokio::process::ChildStdout {}
impl Reader for tokio::process::ChildStderr {}
impl Reader for crate::spool::Tail {
    fn abandon(self) {}

    fn still_copying(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
        let dir = self.dir().to_path_buf();
        // Only for a command that ended on its own and recorded its status:
        // the tail finishes once it has caught up. Without `exit` (its shell
        // was killed) the tail waits for the group, which something the
        // command left running may keep alive with its output elsewhere.
        Some(Arc::new(move || {
            crate::spool::read_exit(&dir).is_some() && crate::spool::nothing_left_running(&dir)
        }))
    }
}

/// How long, past EXIT_DRAIN, a call waits for output that nothing left
/// running holds: its pumps still copying, or its reading still catching up,
/// on a busy machine. The wait ends as soon as the copying does, so it is only
/// long when the machine cannot schedule a `cat` for that long; cutting the
/// output then would drop what the command already wrote, which is the
/// result. The bound is for a pump that cannot finish (stopped, or writing to
/// a full disk), not a guess at how busy a machine gets.
const COPY_DRAIN: Duration = Duration::from_secs(60);

/// The command whose end a call waits for: a child of this process, or the
/// supervisor of an earlier run of the call, which is not.
enum Waiter {
    Child(tokio::process::Child),
    /// Never report the elevation broker as the shell.
    Broker(tokio::process::Child),
    /// `pgid` is the supervisor's process group while it still runs, and
    /// `dir` its spool, where its exit status appears.
    Adopted {
        pgid: Option<i32>,
        dir: PathBuf,
    },
}

impl Waiter {
    /// How it ended. A supervisor that is gone without having recorded an end
    /// was killed.
    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            Waiter::Child(child) | Waiter::Broker(child) => child.wait().await,
            #[cfg(unix)]
            Waiter::Adopted { pgid, dir } => {
                use std::os::unix::process::ExitStatusExt;
                loop {
                    if let Some(code) = crate::spool::read_exit(dir) {
                        return Ok(std::process::ExitStatus::from_raw(code << 8));
                    }
                    if pgid.is_none_or(|pgid| !crate::spool::supervisor_alive(pgid, dir)) {
                        // It may have ended between the two looks.
                        return Ok(std::process::ExitStatus::from_raw(
                            crate::spool::read_exit(dir).map_or(libc::SIGKILL, |code| code << 8),
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
            #[cfg(not(unix))]
            Waiter::Adopted { .. } => Err(std::io::Error::other("no supervisor on this platform")),
        }
    }
}

/// The script of a supervised command: `body` runs in a subshell of the login
/// shell, which is the leader of the command's group and records `body`'s
/// exit status in the spool when it ends. A subshell, so that `$$` and the
/// group id are still one number, and so that a command that `exec`s or
/// `exit`s ends only itself; the closing parenthesis has a line to itself, for
/// a command that ends in a comment.
fn supervised_script(body: &str, dir: &Path) -> String {
    let dir = quoted(dir);
    format!(
        "(\n{body}\n)\n__bruh_st=$?\n\
         echo $__bruh_st > {dir}/exit.tmp && mv {dir}/exit.tmp {dir}/exit\n\
         exit $__bruh_st\n"
    )
}

/// `inner` behind a launcher that hands it the script source on fd 9 (see
/// [`SOURCE_TO_FD9`]); the caller sets the source as the launcher's stdin. With
/// a spool the launcher is the supervisor, which also wires the spool and makes
/// the group the OOM killer's first choice over bruh
/// ([`crate::process::oom::SHELL_PREFIX`]).
fn shell_launcher(
    inner: &tokio::process::Command,
    spool: Option<&Path>,
) -> tokio::process::Command {
    let inner = inner.as_std();
    let mut cmd = tokio::process::Command::new("/bin/sh");
    if let Some(dir) = spool {
        crate::process::oom::below_children();
        cmd.arg("-c")
            .arg(format!(
                "{}{}",
                crate::process::oom::SHELL_PREFIX,
                crate::spool::SUPERVISOR
            ))
            .arg("bruh-supervisor")
            .arg(dir);
    } else {
        cmd.args(["-c", SOURCE_TO_FD9, "bruh-launcher"]);
    }
    cmd.arg(inner.get_program()).args(inner.get_args());
    for (name, value) in inner.get_envs() {
        match value {
            Some(value) => cmd.env(name, value),
            None => cmd.env_remove(name),
        };
    }
    cmd
}

/// The result of a call whose command was started and never finished, and is
/// not running: the journal said it ran, the spool has no end.
fn cut_off(dir: &Path) -> Done {
    Done::err(format!(
        "(interrupted: bruh restarted while this command was running, and it is no longer \
         running. It may have partly run: check its effects before repeating it. What it \
         wrote before then is in {}/stdout and {}/stderr.)",
        dir.display(),
        dir.display()
    ))
}

struct SpillStream {
    file: tokio::io::BufWriter<tokio::fs::File>,
    temp: tempfile::TempPath,
    written: usize,
}

struct StreamCapture {
    head: String,
    total_bytes: usize,
    ends_with_nl: bool,
    all_whitespace: bool,
    utf8: crate::utf8::Utf8Stream,
    decoded: String,
    spill: Option<SpillStream>,
    spill_error: Option<std::io::Error>,
    scratchpad: Option<PathBuf>,
    /// Reads every line for test results, whatever the cap keeps.
    tests: Option<super::test_report::Scan>,
}

impl StreamCapture {
    fn new(scratchpad: Option<PathBuf>, tests: Option<super::test_report::Scan>) -> Self {
        Self {
            tests,
            head: String::new(),
            total_bytes: 0,
            ends_with_nl: false,
            all_whitespace: true,
            utf8: crate::utf8::Utf8Stream::default(),
            decoded: String::new(),
            spill: None,
            spill_error: None,
            scratchpad,
        }
    }

    async fn push_lossy(&mut self, chunk: &[u8]) {
        let mut decoded = std::mem::take(&mut self.decoded);
        self.utf8.decode_lossy(chunk, &mut decoded);
        self.push_str(&decoded).await;
        decoded.clear();
        self.decoded = decoded;
    }

    async fn push_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        if let Some(tests) = &mut self.tests {
            tests.push(s);
        }
        self.total_bytes += s.len();
        self.ends_with_nl = s.ends_with('\n');
        if self.all_whitespace && !s.trim().is_empty() {
            self.all_whitespace = false;
        }
        if self.spill.is_none() && self.spill_error.is_none() {
            if self.head.len() + s.len() <= MAX_BYTES {
                self.head.push_str(s);
                return;
            }
            // Keep at most MAX_BYTES in `head` (on a char boundary) and stream
            // everything past MAX_BYTES directly to disk.
            let room = MAX_BYTES.saturating_sub(self.head.len());
            let mut take = room.min(s.len());
            while take > 0 && !s.is_char_boundary(take) {
                take -= 1;
            }
            self.head.push_str(&s[..take]);
            let scratchpad = self.scratchpad.clone();
            let created = tokio::task::spawn_blocking(move || -> std::io::Result<SpillStream> {
                let dir = super::spill::output_dir(scratchpad.as_deref())?;
                let temp = SPILL.create_temp(&dir)?;
                let (file, temp) = temp.into_parts();
                Ok(SpillStream {
                    file: tokio::io::BufWriter::with_capacity(
                        64 * 1024,
                        tokio::fs::File::from_std(file),
                    ),
                    temp,
                    written: 0,
                })
            })
            .await
            .map_err(std::io::Error::other)
            .and_then(|res| res);
            match created {
                Ok(mut spill) => {
                    if let Err(err) = spill.file.write_all(self.head.as_bytes()).await {
                        self.spill_error = Some(err);
                    } else {
                        spill.written = self.head.len();
                        if let Err(err) = spill.file.write_all(&s.as_bytes()[take..]).await {
                            self.spill_error = Some(err);
                        } else {
                            spill.written += s.len() - take;
                            self.spill = Some(spill);
                        }
                    }
                }
                Err(err) => {
                    self.spill_error = Some(err);
                }
            }
            return;
        }
        if let Some(spill) = &mut self.spill {
            if let Err(err) = spill.file.write_all(s.as_bytes()).await {
                self.spill_error = Some(err);
                self.spill = None;
            } else {
                spill.written += s.len();
            }
        }
    }

    async fn finish(&mut self) {
        let mut decoded = std::mem::take(&mut self.decoded);
        self.utf8.finish_lossy(&mut decoded);
        if !decoded.is_empty() {
            self.push_str(&decoded).await;
        }
        decoded.clear();
        self.decoded = decoded;
        if let Some(spill) = &mut self.spill
            && let Err(err) = spill.file.flush().await
        {
            self.spill_error = Some(err);
            self.spill = None;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn capture_pipe<R: Reader>(
    pipe: Option<R>,
    scratchpad: Option<PathBuf>,
    shared_total: Arc<AtomicUsize>,
    max_spill_bytes: usize,
    exceeded: Arc<AtomicBool>,
    exceeded_notify: Arc<tokio::sync::Notify>,
    mut detach: tokio::sync::watch::Receiver<bool>,
    tests: Option<super::test_report::Scan>,
    stream: crate::task::output::Stream,
) -> std::io::Result<StreamCapture> {
    let mut cap = StreamCapture::new(scratchpad, tests);
    let Some(mut reader) = pipe else {
        return Ok(cap);
    };
    // A copy as it comes, for a frontend to show while the command runs.
    let mut live = crate::task::output::Writer::current(stream);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = tokio::select! {
            res = reader.read(&mut buf) => res?,
            _ = exceeded_notify.notified() => break,
            _ = detach.wait_for(|detached| *detached) => {
                // The shell is gone but something it started still writes
                // here. Keep reading into nothing, so that a write does not
                // fail on a closed pipe and take it down.
                reader.abandon();
                break;
            }
        };
        if read == 0 {
            break;
        }
        let prev = shared_total.fetch_add(read, Ordering::Relaxed);
        if prev >= max_spill_bytes {
            exceeded.store(true, Ordering::Release);
            exceeded_notify.notify_waiters();
            break;
        }
        let allowed = read.min(max_spill_bytes - prev);
        live.write(&buf[..allowed]);
        cap.push_lossy(&buf[..allowed]).await;
        if allowed < read {
            exceeded.store(true, Ordering::Release);
            exceeded_notify.notify_waiters();
            break;
        }
    }
    live.finish();
    cap.finish().await;
    Ok(cap)
}

#[allow(clippy::too_many_arguments)]
async fn run_bounded<O: Reader, E: Reader>(
    child: Waiter,
    group: crate::process::Group,
    stdout: Option<O>,
    stderr: Option<E>,
    timeout: Option<Duration>,
    scratchpad: Option<PathBuf>,
    max_spill_bytes: usize,
    command: Option<&str>,
) -> Done {
    let left_running = Arc::new(AtomicBool::new(false));
    let escaped = Arc::new(AtomicBool::new(false));
    let mut tests = None;
    let mut done = run_bounded_inner(
        child,
        group,
        stdout,
        stderr,
        timeout,
        scratchpad,
        max_spill_bytes,
        left_running.clone(),
        escaped.clone(),
        command,
        &mut tests,
    )
    .await;
    if let Some(report) = tests {
        done = done.with_tests(vec![report]);
    }
    if escaped.load(Ordering::Acquire) {
        done.text.push_str(
            "\n(something it started left its process group, so stopping the command did not \
             reach it; it still holds the output and was left running)",
        );
    } else if left_running.load(Ordering::Acquire) {
        done.text.push_str(
            "\n(the command finished, but something it started is still running and holds \
             its output, so what it prints from now on is not shown; it was left running)",
        );
    }
    done
}

#[allow(clippy::too_many_arguments)]
async fn run_bounded_inner<O: Reader, E: Reader>(
    mut child: Waiter,
    group: crate::process::Group,
    stdout: Option<O>,
    stderr: Option<E>,
    timeout: Option<Duration>,
    scratchpad: Option<PathBuf>,
    max_spill_bytes: usize,
    left_running: Arc<AtomicBool>,
    escaped: Arc<AtomicBool>,
    command: Option<&str>,
    tests: &mut Option<crate::tool::TestReport>,
) -> Done {
    // Kills counted after this happened while bruh watched the command: for a
    // fresh one, while it ran; for one reattached after a restart, only since
    // the reattach.
    let oom_before = crate::process::oom::kills();
    let (detach_tx, detach_rx) = tokio::sync::watch::channel(false);
    let scan = || command.and_then(super::test_report::Scan::new);
    let shared_total = Arc::new(AtomicUsize::new(0));
    let exceeded = Arc::new(AtomicBool::new(false));
    let exceeded_notify = Arc::new(tokio::sync::Notify::new());

    let copying = stdout
        .as_ref()
        .and_then(Reader::still_copying)
        .or_else(|| stderr.as_ref().and_then(Reader::still_copying));
    // Set while the shell has ended and only bruh's copying is waited for.
    let copying_only = AtomicBool::new(false);
    let cap_out = capture_pipe(
        stdout,
        scratchpad.clone(),
        shared_total.clone(),
        max_spill_bytes,
        exceeded.clone(),
        exceeded_notify.clone(),
        detach_rx.clone(),
        scan(),
        crate::task::output::Stream::Stdout,
    );
    let cap_err = capture_pipe(
        stderr,
        scratchpad.clone(),
        shared_total,
        max_spill_bytes,
        exceeded.clone(),
        exceeded_notify.clone(),
        detach_rx,
        scan(),
        crate::task::output::Stream::Stderr,
    );

    // process_group(0) makes the shell both the process and group leader.
    let leader = match child {
        Waiter::Broker(_) => None,
        _ => group.pgid(),
    };
    let mut timed_out = false;
    // Scoped, so the borrow of `child` ends with the race and the output-cap
    // path below can still reap it.
    let ((out_res, err_res), status_opt) = {
        let work = async {
            let captures = async { tokio::join!(cap_out, cap_err) };
            tokio::pin!(captures);
            let status = async {
                let _live = leader.and_then(crate::task::output::live_shell);
                tokio::select! {
                    res = child.wait() => Some(res),
                    _ = exceeded_notify.notified() => None,
                }
            };
            tokio::pin!(status);
            tokio::select! {
                parts = &mut captures => (parts, status.await),
                status = &mut status => {
                    // The shell is done. Its output is too, unless something
                    // it started kept the pipes: that is a service or a
                    // daemon, and it is left running rather than waited for.
                    // On a busy machine bruh's own output pumps can still be
                    // copying what it wrote, or its reading catching up; that
                    // is waited for, bounded.
                    // From the shell's end on, the deadline holds off whenever
                    // only bruh's copying is left, in the exit drain too.
                    let ended = tokio::time::Instant::now();
                    let (exit_deadline, copy_deadline) =
                        (ended + EXIT_DRAIN, ended + EXIT_DRAIN + COPY_DRAIN);
                    let drained = loop {
                        let only = copying.as_ref().is_some_and(|copying| copying());
                        copying_only.store(only, Ordering::Release);
                        let now = tokio::time::Instant::now();
                        let until = if now < exit_deadline {
                            exit_deadline
                        } else if only && now < copy_deadline {
                            copy_deadline
                        } else {
                            break Err(());
                        };
                        let step = (now + Duration::from_millis(200)).min(until);
                        if let Ok(parts) = tokio::time::timeout_at(step, &mut captures).await {
                            break Ok(parts);
                        }
                    };
                    copying_only.store(false, Ordering::Release);
                    match drained {
                        Ok(parts) => (parts, status),
                        Err(_) => {
                            left_running.store(matches!(status, Some(Ok(_))), Ordering::Release);
                            let _ = detach_tx.send(true);
                            (captures.await, status)
                        }
                    }
                }
            }
        };
        tokio::pin!(work);
        let deadline = async {
            match timeout {
                Some(timeout) => tokio::time::sleep(timeout).await,
                None => std::future::pending().await,
            }
            // A command that ended in time is not stopped, nor reported timed
            // out, while bruh is still copying its output.
            while copying_only.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            parts = &mut work => parts,
            _ = deadline => {
                let timeout = timeout.expect("a deadline passed");
                // Stop the command and everything it started, then let the
                // captures finish: its pipes close with the group, and what was
                // read so far is the model's best clue about how far it got.
                timed_out = true;
                group.signal(crate::process::KILL);
                // The shell dies with its group; the exit drain then lets go
                // of anything that escaped the group and still holds a pipe.
                match tokio::time::timeout(TIMEOUT_DRAIN + EXIT_DRAIN, &mut work).await {
                    Ok(parts) => {
                        escaped.store(left_running.swap(false, Ordering::AcqRel), Ordering::Release);
                        parts
                    }
                    // `group` is still owned and drops here.
                    Err(_) => {
                        return Done::err(format!(
                            "timed out after {}ms and was stopped; something it started kept its \
                             output open, so none could be shown",
                            timeout.as_millis()
                        ));
                    }
                }
            }
        }
    };
    // Why a non-success status ended: the timeout, or the command itself.
    let ending = |status: &std::process::ExitStatus| -> String {
        if timed_out {
            return format!(
                "timed out after {}ms and was stopped",
                timeout.unwrap_or_default().as_millis()
            );
        }
        exit_label(
            status.code(),
            crate::process_run::exit_signal(status),
            crate::process::oom::kills_since(oom_before),
        )
    };

    let hit_cap = exceeded.load(Ordering::Acquire);
    let status = match status_opt {
        Some(Ok(status)) => {
            // It exited on its own; there is nothing left to kill, and the pid
            // may already belong to something else.
            group.release();
            Some(status)
        }
        Some(Err(e)) => return Done::err(format!("wait failed: {e}")),
        None => {
            // Output exceeded `max_spill_bytes`: kill the group immediately.
            drop(group);
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            None
        }
    };

    let mut out = match out_res {
        Ok(c) => c,
        Err(e) => return Done::err(format!("read stdout failed: {e}")),
    };
    let mut err = match err_res {
        Ok(c) => c,
        Err(e) => return Done::err(format!("read stderr failed: {e}")),
    };
    if let (Some(o), Some(e)) = (out.tests.take(), err.tests.take()) {
        *tests = super::test_report::Scan::finish_pair(o, e);
    }

    // What code receives: the exit status and the two streams, when the shell
    // exited on its own rather than being stopped by the deadline or the
    // output cap, or by a signal.
    let exit_code = status
        .as_ref()
        .and_then(std::process::ExitStatus::code)
        .filter(|_| !timed_out && !hit_cap)
        .and_then(|code| u32::try_from(code).ok());
    // A replay of an already finished command owns no group. Use the spool
    // only for its historical result, never for live status or signalling.
    let leader = match &child {
        Waiter::Adopted { pgid: None, dir } => crate::spool::read_pid(dir).filter(|pid| *pid > 1),
        _ => leader,
    };
    let settle = |done: Done, stdout: String, stderr: String| match exit_code {
        Some(code) => done.with_shell_result_from(code, stdout, stderr, leader),
        None => done,
    };

    if out.spill.is_none()
        && err.spill.is_none()
        && out.spill_error.is_none()
        && err.spill_error.is_none()
        && !hit_cap
    {
        let status = status.expect("status present when output did not exceed cap");
        let (stdout, stderr) = (out.head.clone(), err.head.clone());
        let mut text = out.head;
        if !err.head.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&err.head);
        }

        let failed = timed_out || !status.success();
        if failed {
            let label = ending(&status);
            text = if text.trim().is_empty() {
                format!("({label}, no output)")
            } else {
                format!("{}\n({label})", text.trim_end())
            };
        } else if text.trim().is_empty() {
            text = "(no output)".to_string();
        }

        let (text, spills) = if text.len() > MAX_BYTES {
            let text = tokio::task::spawn_blocking(move || {
                SPILL.cap_in_scratchpad(text, MAX_BYTES, scratchpad.as_deref())
            })
            .await
            .unwrap_or_else(|_| "[output was too large and could not be truncated]".into());
            let saved = super::spill::parse_marker_path(&text);
            (text, saved.into_iter().collect())
        } else {
            (text, Vec::new())
        };
        let done = if failed {
            Done::err(text)
        } else {
            Done::ok(text)
        };
        return settle(done.with_spill_files(spills), stdout, stderr);
    }

    // At least one stream spilled to disk or hit the hard output cap.
    let failed = hit_cap || timed_out || status.as_ref().is_some_and(|s| !s.success());
    let exit_label = if hit_cap {
        None
    } else {
        status
            .as_ref()
            .filter(|s| timed_out || !s.success())
            .map(ending)
    };
    let quiet = !hit_cap && out.all_whitespace && err.all_whitespace;

    let mut head = out.head.clone();
    if !err.head.is_empty() && head.len() < MAX_BYTES {
        if !head.is_empty() && !head.ends_with('\n') {
            head.push('\n');
        }
        let room = MAX_BYTES.saturating_sub(head.len());
        let mut take = room.min(err.head.len());
        while take > 0 && !err.head.is_char_boundary(take) {
            take -= 1;
        }
        head.push_str(&err.head[..take]);
    }
    let shown = head.len();

    let sep_len = usize::from(out.total_bytes > 0 && err.total_bytes > 0 && !out.ends_with_nl);
    let total_bytes = out.total_bytes + sep_len + err.total_bytes;
    let (out_head, out_total) = (out.head.clone(), out.total_bytes);
    let (err_head, err_total) = (err.head.clone(), err.total_bytes);
    let label = exit_label.clone();
    let keep_streams = exit_code.is_some();

    // The model's file holds both streams, as its text does; code's fields
    // each keep a file of their own stream when it spilled.
    let (saved, out_saved, err_saved) = tokio::task::spawn_blocking(move || {
        let copy = |e: &std::io::Error| std::io::Error::new(e.kind(), e.to_string());
        let combined = (!quiet).then(|| -> std::io::Result<PathBuf> {
            if let Some(e) = out.spill_error.as_ref().or(err.spill_error.as_ref()) {
                return Err(copy(e));
            }
            let dir = super::spill::output_dir(scratchpad.as_deref())?;
            let (file, temp) = SPILL.create_temp(&dir)?.into_parts();
            let mut dst = std::io::BufWriter::new(file);
            match &out.spill {
                Some(spill) => {
                    std::io::copy(&mut std::fs::File::open(&spill.temp)?, &mut dst)?;
                }
                None => dst.write_all(out.head.as_bytes())?,
            }
            if out.total_bytes > 0 && err.total_bytes > 0 && !out.ends_with_nl {
                dst.write_all(b"\n")?;
            }
            match &err.spill {
                Some(spill) => {
                    std::io::copy(&mut std::fs::File::open(&spill.temp)?, &mut dst)?;
                }
                None => dst.write_all(err.head.as_bytes())?,
            }
            if let Some(label) = &label {
                let need_nl = if err.total_bytes > 0 {
                    !err.ends_with_nl
                } else {
                    !out.ends_with_nl
                };
                if need_nl {
                    dst.write_all(b"\n")?;
                }
                writeln!(dst, "({label})")?;
            }
            dst.flush()?;
            temp.keep().map_err(|e| e.error)
        });
        // Only a result code receives needs them; otherwise they go.
        let keep = |spill: Option<SpillStream>, error: Option<std::io::Error>| {
            if !keep_streams {
                return None;
            }
            if let Some(error) = error {
                return Some(Err(error));
            }
            let spill = spill?;
            drop(spill.file);
            Some(spill.temp.keep().map_err(|e| e.error))
        };
        let out_saved = keep(out.spill, out.spill_error);
        let err_saved = keep(err.spill, err.spill_error);
        (combined, out_saved, err_saved)
    })
    .await
    .unwrap_or_else(|e| (Some(Err(std::io::Error::other(e))), None, None));
    let spills = [&saved, &out_saved, &err_saved]
        .into_iter()
        .filter_map(|saved| saved.as_ref()?.as_ref().ok().cloned())
        .collect();
    let field = |head: String, total: usize, saved: Option<std::io::Result<PathBuf>>| match saved {
        None => head,
        Some(saved) => format!("{head}\n\n{}", SPILL.note(head.len(), total, &saved)),
    };
    let stdout = field(out_head, out_total, out_saved);
    let stderr = field(err_head, err_total, err_saved);

    let text = match saved {
        None => match exit_label {
            Some(label) => format!("({label}, no output)"),
            None => "(no output)".to_string(),
        },
        Some(saved) => {
            let note = if hit_cap {
                SPILL.killed_note(shown, max_spill_bytes, &saved)
            } else {
                SPILL.note(shown, total_bytes, &saved)
            };
            format!("{head}\n\n{note}")
        }
    };
    let done = if failed {
        Done::err(text)
    } else {
        Done::ok(text)
    };
    settle(done.with_spill_files(spills), stdout, stderr)
}

/// A command as a person reads it: without the `cd` into the directory it
/// already ran in, and as the files it read and searched when that is all it
/// did, with the commits it made and the tests it ran. A command none of these
/// applies to is left to the frontend as written.
impl ToolRenderer for Bash {
    fn render(&self, args: &serde_json::Value, done: &Done) -> Option<ToolPresentation> {
        let command = args.get("command")?.as_str()?;
        let shell = bruh_shell::describe(command);
        let commits = done.commits().to_vec();
        let pushes = done.pushes().to_vec();
        let tests = done.tests().first().cloned().map(Box::new);
        if shell.cd.is_none()
            && shell.actions.is_empty()
            && commits.is_empty()
            && pushes.is_empty()
            && tests.is_none()
        {
            return None;
        }
        let (output_lines, exit) = output_shape(&done.text, done.is_error);
        Some(ToolPresentation::Command(Command {
            shell,
            output_lines,
            exit,
            commits,
            pushes,
            tests,
        }))
    }
}

/// Why a command that did not succeed ended, from its shell's exit `code` or
/// the `signal` that killed it, and the OOM kills seen while it ran
/// ([`crate::process::oom::kills_since`]).
///
/// SIGKILL is named, both as a signal and as the status 137 (128 + 9) a shell
/// reports for a command killed by it: it is what the OOM killer sends, and a
/// bare "killed" leaves the model guessing. With OOM kills, the label says the
/// command likely ran out of memory, whatever its status: a build whose
/// compiler was killed exits with its own code.
fn exit_label(code: Option<i32>, signal: Option<i32>, oom_kills: u64) -> String {
    let sigkill = crate::process::KILL;
    let mut label = match (code, signal) {
        (Some(code), _) if code == 128 + sigkill => format!("exit {code}, killed by SIGKILL"),
        (Some(code), _) => format!("exit {code}"),
        (None, Some(signal)) => match crate::process_run::signal_name(signal) {
            Some(name) => format!("killed by {name}"),
            None => format!("killed by signal {signal}"),
        },
        (None, None) => "killed by signal".to_owned(),
    };
    if oom_kills > 0 {
        let processes = if oom_kills == 1 {
            "process"
        } else {
            "processes"
        };
        label.push_str(&format!(
            "; likely out of memory: the kernel's OOM killer killed {oom_kills} {processes} \
             while it ran"
        ));
    }
    label
}

/// How many lines the command printed, and the exit status it failed with,
/// from the result text this tool wrote: the output, then `(exit N)` on a line
/// of its own, or `(exit N, no output)` alone, then any truncation note. The
/// ending may say more after the code (`(exit 137, killed by SIGKILL)`, an
/// out-of-memory note) or name a signal instead (`(killed by SIGKILL)`).
fn output_shape(text: &str, is_error: bool) -> (usize, Option<i32>) {
    let text = match text.strip_prefix(PIPE_NOTE_START) {
        Some(rest) => rest.split_once('\n').map_or("", |(_, rest)| rest),
        None => text,
    };
    let text = match text.rfind("\n\n[truncated: ") {
        Some(at) if text.ends_with(']') && text[at..].contains(" bytes shown") => &text[..at],
        _ => text,
    };
    if text == "(no output)" {
        return (0, None);
    }
    if !is_error {
        return (text.lines().count(), None);
    }
    // The code is the number the ending starts with; what follows explains it.
    let code = |s: &str| {
        let rest = s.strip_prefix("(exit ")?;
        let digits = rest
            .char_indices()
            .find(|&(at, c)| !(c.is_ascii_digit() || (at == 0 && c == '-')))
            .map_or(rest, |(at, _)| &rest[..at]);
        digits.parse().ok()
    };
    if let Some(alone) = text.strip_suffix(", no output)") {
        return (0, code(alone));
    }
    let note = |line: &str| {
        (line.starts_with("(exit ")
            || line.starts_with("(killed by ")
            || line.starts_with("(timed out after "))
            && line.ends_with(')')
    };
    match text.rsplit_once('\n') {
        Some((body, last)) if note(last) => (body.lines().count(), code(&last[..last.len() - 1])),
        _ => (text.lines().count(), None),
    }
}

/// Structured child processes for a coordinator's host, with the same user
/// PATH as ordinary commands. Never elevated. The model-facing `run` above, its
/// combined output and its truncation are unaffected.
#[async_trait]
impl crate::process_run::Runner for Bash {
    async fn run_process(
        &self,
        request: crate::process_run::Request,
        ctx: &ToolCtx,
    ) -> Result<crate::process_run::Output, String> {
        let path = self.path.get().await;
        Ok(crate::process_run::run(request, &ctx.cwd, path).await)
    }

    async fn spawn_process(
        &self,
        request: crate::process_run::Request,
        pipes: crate::process_run::Pipes,
        ctx: &ToolCtx,
    ) -> Result<Result<crate::process_run::Spawned, i32>, String> {
        let path = self.path.get().await;
        Ok(crate::process_run::spawn(&request, pipes, &ctx.cwd, path))
    }
}

#[cfg(test)]
mod tests {
    use super::super::bash_source::script_source;
    use super::super::test_support::*;
    use super::*;
    use crate::tool::ShellExit;
    use serde_json::json;

    // Apple's process search excludes ancestors unless explicitly enabled.
    #[cfg(target_os = "macos")]
    const MATCH_ANCESTORS: &str = "-a";
    #[cfg(not(target_os = "macos"))]
    const MATCH_ANCESTORS: &str = "";

    // Check the process metadata separately from the deterministic result.
    fn check_shell_ids(mut out: Done) -> Done {
        let fields = out.value.as_deref_mut().unwrap().as_object_mut().unwrap();
        let pid = fields.remove("pid").unwrap();
        assert!(pid.as_u64().unwrap() > 1);
        assert_eq!(fields.remove("pgid"), Some(pid));
        out
    }

    fn process_search_script() -> String {
        let marker = format!("bruh-shell-search-{}", uuid::Uuid::new_v4());
        format!(
            "sleep 30 >/dev/null 2>&1 &\njob=$!\ntrap 'kill \"$job\" 2>/dev/null || :' EXIT\n\
             pgrep {MATCH_ANCESTORS} -f {marker}; search=$?\n\
             [ \"$search\" = 1 ] || {{ printf 'search=%s shell=%s\\n' \"$search\" \"$$\"; exit 97; }}\n\
             pkill {MATCH_ANCESTORS} -f {marker}; [ \"$?\" = 1 ] || exit 98\n\
             shopt -q login_shell || exit 90\n\
             [ \"$#\" = 0 ] || exit 91\n\
             [ -c /dev/stdin ] || exit 92\n\
             if {{ : <&9; }} 2>/dev/null; then exit 94; fi\n\
             test -f cwd-probe || exit 93\n"
        )
    }

    #[tokio::test]
    async fn shell_startup_cannot_silently_discard_the_script() {
        let dir = tempfile::tempdir().unwrap();
        let startup = dir.path().join("startup");
        std::fs::write(&startup, "exec 9</dev/null\n").unwrap();
        let mut inner = bash_script_command(None);
        inner.env("BASH_ENV", startup);
        let out = shell_launcher(&inner, None)
            .stdin(script_source("printf ran").unwrap())
            .output()
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(125));
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("could not read the Bash script"));
    }

    /// A startup file that reads stdin finds `/dev/null`, not the script.
    #[tokio::test]
    async fn shell_startup_cannot_consume_the_script_from_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let startup = dir.path().join("startup");
        std::fs::write(&startup, "cat >/dev/null\n").unwrap();
        for spool in [None, Some(dir.path())] {
            let mut inner = bash_script_command(spool);
            inner.env("BASH_ENV", &startup);
            let out = shell_launcher(&inner, spool)
                .stdin(script_source("printf ran >&2").unwrap())
                .output()
                .await
                .unwrap();
            assert!(out.status.success());
            let stderr = match spool {
                Some(dir) => std::fs::read(dir.join("stderr")).unwrap(),
                None => out.stderr,
            };
            assert_eq!(stderr, b"ran");
        }
    }

    /// Nothing bruh adds may become part of an unfinished command.
    #[tokio::test]
    async fn an_unfinished_command_takes_in_nothing_of_bruhs() {
        let (_dir, ctx) = fixture();
        let bash = Bash::with_elevation(Elevation {
            program: "/usr/bin/env".into(),
            args: vec![],
            shell: "/bin/bash".into(),
        });
        for (sudo, withheld) in [(false, false), (false, true), (true, false)] {
            let call = async |command: &str| {
                let args = json!({ "command": command, "sudo": sudo });
                if withheld {
                    crate::task::output::withhold(run(&bash, &ctx, args)).await
                } else {
                    run(&bash, &ctx, args).await
                }
            };
            // Nor does a last backslash continue into anything.
            let out = call("echo end \\").await;
            assert!(out.text.contains("end"), "{}", out.text);
            // A subshell around the command, the supervisor's or the watched
            // one, makes this a syntax error.
            if sudo {
                call("cat >heredoc <<EOF\nhello").await;
                assert_eq!(read(&ctx, "heredoc"), "hello\n");
                std::fs::remove_file(ctx.cwd.join("heredoc")).unwrap();
            }
            for operator in ["&&", "||", "|", "&& # then"] {
                let out = call(&format!("touch ran {operator}")).await;
                assert!(out.is_error, "{}", out.text);
                assert!(!ctx.cwd.join("ran").exists());
            }
        }
    }

    /// In a process of its own, for its `HOME`: `~/.bash_logout` must not come
    /// between the last pipeline and the trap. Ubuntu's ends in a failing test.
    #[tokio::test]
    async fn unspooled_shell_preserves_final_pipeline_status_in_exit_trap() {
        const HOME: &str = "BRUH_TEST_LOGOUT_HOME";
        if std::env::var_os(HOME).is_none() {
            let home = tempfile::tempdir().unwrap();
            std::fs::write(home.path().join(".bash_logout"), "false\n").unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tools::bash::tests::unspooled_shell_preserves_final_pipeline_status_in_exit_trap",
                ])
                .env(HOME, "1")
                .env("HOME", home.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let (_dir, ctx) = fixture();
        let bash = Bash::default();
        for command in [
            "trap 'echo \"${PIPESTATUS[*]}\"' EXIT; false | true",
            "trap 'echo \"${PIPESTATUS[*]}\"' EXIT; false | true # why",
        ] {
            let args = json!({ "command": command });
            let out = crate::task::output::withhold(run(&bash, &ctx, args)).await;
            assert_eq!(out.text, "1 0\n");
        }
    }

    #[tokio::test]
    async fn process_search_does_not_match_the_tool_shell() {
        let (_dir, ctx) = fixture();
        std::fs::write(ctx.cwd.join("cwd-probe"), "").unwrap();
        let bash = Bash {
            path: ToolPath::Fixed(Some("/bruh/test-path:/usr/bin:/bin".into())),
            ..Bash::default()
        };
        for background in [false, true] {
            let command = format!(
                "{}printf '%s\\n' \"$PATH\"; printf 'stderr\\n' >&2; exit 23",
                process_search_script()
            );
            let out = run(
                &bash,
                &ctx,
                json!({ "command": command, "background": background }),
            )
            .await;
            let out = check_shell_ids(out);
            assert_eq!(
                out.value.as_deref(),
                Some(
                    &json!({"exitCode":23, "stdout":"/bruh/test-path:/usr/bin:/bin\n", "stderr":"stderr\n"})
                ),
                "{}",
                out.text
            );
        }
    }

    #[tokio::test]
    async fn a_detached_shell_also_avoids_process_self_matches() {
        let (_dir, ctx) = fixture();
        std::fs::write(ctx.cwd.join("cwd-probe"), "").unwrap();
        let command = format!(
            "{}printf ready > ready.tmp; mv ready.tmp ready",
            process_search_script()
        );
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": command, "detach": true }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        eventually("the detached command did not finish", || {
            ctx.cwd.join("ready").exists()
        })
        .await;
        assert_eq!(read(&ctx, "ready"), "ready");
    }

    /// The authentication prompt shows the broker's arguments.
    #[tokio::test]
    async fn the_elevation_broker_is_given_the_command_to_show() {
        let (_dir, ctx) = fixture();
        let bash = Bash::with_elevation(Elevation {
            program: "/usr/bin/printf".into(),
            args: vec!["%s\\n".into()],
            shell: "/bin/bash".into(),
        });
        let args = json!({ "command": "echo approve-me", "sudo": true });
        let out = run(&bash, &ctx, args).await;
        assert!(out.text.starts_with("/bin/bash\n-lc\n"), "{}", out.text);
        assert!(out.text.contains("&& echo approve-me\n"), "{}", out.text);
    }

    #[tokio::test]
    async fn git_shells_avoid_process_self_matches_too() {
        let (_dir, ctx) = fixture();
        // Not a login shell, so only the search itself.
        let marker = format!("bruh-git-search-{}", uuid::Uuid::new_v4());
        let out = run_git_script(
            // More than one argument could hold, and than a pipe buffers.
            format!(
                ": '{}'\npgrep {MATCH_ANCESTORS} -f {marker}; [ \"$?\" = 1 ] && echo ran",
                "x".repeat(200_000)
            ),
            &ctx.cwd,
            None,
            Duration::from_secs(20),
        )
        .await;
        assert_eq!(out.as_deref(), Some("ran\n"));
    }

    /// In a process of its own: `TMPDIR` is the whole process's.
    #[tokio::test]
    async fn commands_run_without_a_usable_temporary_directory() {
        const CWD: &str = "BRUH_TEST_NO_TMPDIR_CWD";
        let Some(cwd) = std::env::var_os(CWD) else {
            let (_dir, ctx) = fixture();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tools::bash::tests::commands_run_without_a_usable_temporary_directory",
                ])
                .env(CWD, &ctx.cwd)
                .env("TMPDIR", ctx.cwd.join("missing"))
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        };
        let ctx = ToolCtx { cwd: cwd.into() };
        assert!(tempfile::tempfile().is_err());
        let bash = Bash::with_elevation(Elevation {
            program: "/usr/bin/env".into(),
            args: vec![],
            shell: "/bin/bash".into(),
        });
        for extra in [
            json!({}),
            json!({ "background": true }),
            json!({ "sudo": true }),
        ] {
            let mut args = extra;
            args["command"] = json!("echo ran");
            let out = run(&bash, &ctx, args).await;
            assert!(!out.is_error && out.text.contains("ran"), "{}", out.text);
        }
        let left = Duration::from_secs(20);
        let out = run_git_script("echo ran".into(), &ctx.cwd, None, left).await;
        assert_eq!(out.as_deref(), Some("ran\n"));
    }

    #[tokio::test]
    async fn a_command_with_a_nul_byte_is_refused() {
        let (_dir, ctx) = fixture();
        let command = "touch ran\n\0echo b";
        let out = run(&Bash::default(), &ctx, json!({ "command": command })).await;
        assert!(
            out.is_error && out.text.contains("NUL byte"),
            "{}",
            out.text
        );
        assert!(!ctx.cwd.join("ran").exists());
    }

    #[test]
    fn finds_path_after_shell_startup_chatter() {
        let path = path_from_env(b"welcome\nPATH=/old\nHOME=/home/me\nPATH=/wanted/bin:/bin\n")
            .expect("PATH");
        assert_eq!(path, OsString::from("/wanted/bin:/bin"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn asks_a_different_user_shell_only_for_its_environment() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let shell = dir.path().join("not-bash");
        // Never open for writing here, so no concurrent fork can make it ETXTBSY.
        bruh_testkit::write_executable(
            &shell,
            "#!/bin/sh\nprintf 'startup chatter\\nPATH=/from/user-shell:/bin\\n'\n",
            0o755,
        );

        let path = path_from_shell(&shell, Duration::from_secs(1))
            .await
            .expect("detected PATH");

        assert_eq!(path, OsString::from("/from/user-shell:/bin"));
    }

    #[tokio::test]
    async fn ordinary_foreground_commands_return_owned_work() {
        let (_dir, ctx) = fixture();
        let out = Bash::default()
            .run(json!({ "command": "printf foreground" }), &ctx)
            .await;
        let ToolOut::Deferred(work) = out else {
            panic!("ordinary commands must be owned before observation");
        };
        assert!(matches!(
            work.mode,
            crate::tool::WaitMode::New {
                background: false,
                ..
            }
        ));
        assert_eq!(
            check_shell_ids(work.await),
            Done::ok("foreground").with_shell_result(0, "foreground".into(), String::new())
        );
    }

    #[tokio::test]
    async fn elevated_commands_remain_inline_and_non_detachable() {
        let (_dir, ctx) = fixture();
        let bash = Bash::with_elevation(Elevation {
            program: "/usr/bin/env".into(),
            args: Vec::new(),
            shell: "/bin/bash".into(),
        });
        let out = bash
            .run(json!({ "command": "printf elevated", "sudo": true }), &ctx)
            .await;
        let ToolOut::Done(done) = out else {
            panic!("native authentication must not be detached");
        };
        assert_eq!(
            done,
            Done::ok("elevated").with_shell_result(0, "elevated".into(), String::new())
        );
    }

    #[tokio::test]
    async fn returns_stdout() {
        let (_d, ctx) = fixture();

        let out = run(&Bash::default(), &ctx, json!({ "command": "echo hello" })).await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "hello\n");
    }

    #[tokio::test]
    async fn runs_in_the_context_directory() {
        let (_d, ctx) = fixture();
        write(&ctx, "marker.txt", "");

        let out = run(&Bash::default(), &ctx, json!({ "command": "ls" })).await;

        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("marker.txt"), "{}", out.text);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_quiet_commit_and_its_push_are_presented() {
        let (_d, ctx) = fixture();
        let git = "git -c user.name=Ada -c user.email=ada@example.com";
        let setup = "export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null && \
             git init -q --bare remote.git && git init -q -b main repo && git -C repo remote add origin ../remote.git";
        let out = run(&Bash::default(), &ctx, json!({ "command": setup })).await;
        assert!(!out.is_error, "{}", out.text);
        // `-q` prints no summary line: git's own record says what was made.
        let command = format!(
            "cd repo && export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null && \
             printf 'x\\n' > a.txt && git add a.txt && {git} commit -qm 'Add a' && git push -q -u origin main"
        );
        let args = json!({ "command": command });
        let out = run(&Bash::default(), &ctx, args.clone()).await;
        assert!(!out.is_error, "{}", out.text);
        let [commit] = out.commits() else {
            panic!("one commit: {}: {:?}", out.text, out.commits());
        };
        assert_eq!(
            (commit.subject.as_str(), commit.author.as_str()),
            ("Add a", "Ada")
        );
        let [push] = out.pushes() else {
            panic!("one push: {:?}", out.pushes());
        };
        assert_eq!(
            (push.remote.as_str(), push.branch.as_str()),
            ("origin", "main")
        );
        assert_eq!(push.commits, std::slice::from_ref(&commit.hash));
        let Some(ToolPresentation::Command(shown)) = Bash::default().render(&args, &out) else {
            panic!("a commit and a push are presented");
        };
        assert_eq!(
            (shown.commits.as_slice(), shown.pushes.as_slice()),
            (out.commits(), out.pushes())
        );
        // A push alone is presented too, though the command did nothing else.
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": format!("export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null && {git} -C repo commit -q --allow-empty -m Empty") }),
        )
        .await;
        assert_eq!(out.commits().len(), 1, "{}", out.text);
        let args = json!({ "command": "git -C repo push -q" });
        let out = run(&Bash::default(), &ctx, args.clone()).await;
        assert!(out.commits().is_empty());
        assert_eq!(out.pushes().len(), 1, "{}", out.text);
        assert!(matches!(
            Bash::default().render(&args, &out),
            Some(ToolPresentation::Command(Command { ref pushes, .. })) if pushes.len() == 1
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_commit_the_command_made_comes_with_its_details_and_a_presentation() {
        let (_d, ctx) = fixture();
        std::fs::create_dir(ctx.cwd.join("repo")).unwrap();
        let git = "git -c user.name=Ada -c user.email=ada@example.com";
        let command = format!(
            "cd repo && export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null && git init -q -b main && \
             printf 'x\\n' > a.txt && git add a.txt && {git} commit -m 'Add a' -m 'Body.'"
        );
        let args = json!({ "command": command });
        let out = run(&Bash::default(), &ctx, args.clone()).await;
        assert!(!out.is_error, "{}", out.text);
        let [commit] = out.commits() else {
            panic!("one commit: {:?}", out.commits());
        };
        assert_eq!(commit.subject, "Add a");
        assert_eq!(commit.body, "Body.");
        assert_eq!(commit.author, "Ada");
        assert_eq!(commit.branch.as_deref(), Some("main"));
        assert_eq!(commit.hash.len(), 40);
        assert_eq!(commit.files.len(), 1);
        assert_eq!(
            (commit.files[0].added, commit.files[0].removed),
            (Some(1), Some(0))
        );
        let Some(ToolPresentation::Command(shown)) = Bash::default().render(&args, &out) else {
            panic!("a commit is presented");
        };
        assert_eq!(shown.commits, out.commits());
        // A command that merely prints such a line commits nothing.
        let echo = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "echo '[main 1a2b3c4] fake'" }),
        )
        .await;
        assert!(echo.commits().is_empty());
        // One git cannot describe (here: no repository) keeps its summary line.
        let fallback = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "git() { echo '[main 1a2b3c4] Summary only'; }; git commit" }),
        )
        .await;
        let [commit] = fallback.commits() else {
            panic!("one commit: {:?}", fallback.commits());
        };
        assert_eq!(
            (
                commit.hash.as_str(),
                commit.subject.as_str(),
                commit.author.as_str()
            ),
            ("1a2b3c4", "Summary only", "")
        );
        // `git -C` from outside the repository is described there; a commit
        // after a later `cd` is looked for in the first directory only.
        let git_c = format!(
            "export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null && printf 'y\\n' > repo/b.txt && \
             {git} -C repo add b.txt && {git} -C repo commit -m 'Add b'"
        );
        let out = run(&Bash::default(), &ctx, json!({ "command": git_c })).await;
        let [commit] = out.commits() else {
            panic!("{}: {:?}", out.text, out.commits())
        };
        assert_eq!((commit.subject.as_str(), commit.hash.len()), ("Add b", 40));
        std::fs::create_dir(ctx.cwd.join("other")).unwrap();
        let later = format!(
            "cd repo && export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null && printf 'z\\n' > c.txt && git add c.txt && \
             {git} commit -m 'In repo' && cd ../other && git init -q -b main && printf 'w\\n' > d.txt && git add d.txt && \
             {git} commit -m 'In other'"
        );
        let out = run(&Bash::default(), &ctx, json!({ "command": later })).await;
        let described: Vec<_> = out
            .commits()
            .iter()
            .map(|c| (c.subject.as_str(), c.hash.len()))
            .collect();
        assert_eq!(described[0], ("In repo", 40));
        assert_eq!(described[1].0, "In other");
        assert!(
            described[1].1 < 40,
            "looked for in the first directory: {described:?}"
        );
        // No leading cd and no exploration: presented because it committed.
        let args =
            json!({ "command": "git() { echo '[main 1a2b3c4] Summary only'; }; git commit" });
        let Some(ToolPresentation::Command(shown)) = Bash::default().render(&args, &fallback)
        else {
            panic!("a commit alone is presented");
        };
        assert_eq!(shown.commits, fallback.commits());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_describing_script_must_succeed_within_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let left = Duration::from_secs(5);
        let ok = run_git_script("printf described".into(), dir.path(), None, left).await;
        assert_eq!(ok.as_deref(), Some("described"));
        // A description that then fails is none.
        assert!(
            run_git_script("printf described; exit 1".into(), dir.path(), None, left)
                .await
                .is_none()
        );
        // Nor is more than a description.
        let flood = format!(
            "head -c {} /dev/zero",
            super::super::commit::MAX_SHOW_BYTES + 1
        );
        assert!(
            run_git_script(flood, dir.path(), None, left)
                .await
                .is_none()
        );
        // It finds the git the command found, on the command's PATH. The stubs
        // are never open for writing in this process: a child another test
        // forks meanwhile would inherit that handle and make running it fail
        // (ETXTBSY).
        let stub = |name: &str, script: &str| {
            let bin = dir.path().join(name);
            std::fs::create_dir(&bin).unwrap();
            let git = bin.join("git");
            bruh_testkit::write_executable(&git, script, 0o755);
            std::ffi::OsString::from(format!("{}:/usr/bin:/bin", bin.display()))
        };
        let plain = stub("plain", "#!/bin/sh\necho stub git\n");
        let tool = stub(
            "tool",
            "#!/bin/sh\nfor a in \"$@\"; do case $a in commit) echo '[main 1a2b3c4] Stubbed'; exit 0;; -s) printf '1a2b3c4d\\0Stub Git\\0s@g\\0d\\0Stubbed'; exit 0;; esac; done\n",
        );
        let found = run_git_script("git show".into(), dir.path(), Some(plain), left).await;
        assert_eq!(found.as_deref(), Some("stub git\n"));
        // And through the tool: the git the command ran describes the commit.
        let bash = Bash::default().with_path(Some(tool));
        let ctx = ToolCtx {
            cwd: dir.path().to_path_buf(),
        };
        let out = run(&bash, &ctx, json!({ "command": "git commit -m Stubbed" })).await;
        let [commit] = out.commits() else {
            panic!("{}: {:?}", out.text, out.commits())
        };
        assert_eq!(commit.author, "Stub Git");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_test_run_is_read_from_both_streams_however_long_the_output() {
        let (_d, ctx) = fixture();
        // Far past what the result keeps: the totals come at the very end,
        // the binary's name on stderr as cargo prints it.
        let command = "cargo() { echo '     Running tests/a.rs (target/debug/deps/a-1)' >&2; \
                       for i in $(seq 1 20000); do echo \"test t$i ... ok\"; done; \
                       echo 'test result: ok. 20000 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.00s'; }; cargo test";
        let args = json!({ "command": command });
        let out = run(&Bash::default(), &ctx, args.clone()).await;
        assert!(!out.is_error, "{}", out.text);
        assert!(
            !out.text.contains("test result"),
            "the totals are past what the text keeps"
        );
        let [report] = out.tests() else {
            panic!("one run: {:?}", out.tests());
        };
        assert_eq!((report.passed, report.duration_ms), (20000, Some(2000)));
        assert_eq!(report.suites[0].name, "a tests/a.rs");
        let Some(ToolPresentation::Command(shown)) = Bash::default().render(&args, &out) else {
            panic!("a test run is presented");
        };
        assert_eq!(shown.tests.as_deref(), Some(report));
        // A command that names no runner is not read, whatever it prints.
        let plain = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "echo \"tes\"\"t result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\"" }),
        )
        .await;
        assert!(plain.text.contains("test result: ok."), "{}", plain.text);
        assert!(plain.tests().is_empty());
    }

    #[tokio::test]
    async fn restores_the_detected_path_inside_bash() {
        let (_d, ctx) = fixture();
        let bash = Bash::default().with_path(Some(OsString::from("/from/user-shell:/bin")));

        let out = run(&bash, &ctx, json!({ "command": "printf %s \"$PATH\"" })).await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "/from/user-shell:/bin");
    }

    #[tokio::test]
    async fn service_requires_owned_background_execution() {
        let (_d, ctx) = fixture();
        let bash = Bash::default();
        for options in [
            json!({}),
            json!({ "background": false }),
            json!({ "background": true, "detach": true }),
            json!({ "background": true, "sudo": true }),
        ] {
            let mut args = options;
            args["command"] = json!("touch ran");
            args["service"] = json!(true);
            let out = run(&bash, &ctx, args).await;
            assert!(out.is_error && out.text.contains("service requires background: true"));
        }
        assert!(!ctx.cwd.join("ran").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detach_rejects_options_that_imply_bruh_ownership() {
        let (_d, ctx) = fixture();
        let bash = Bash::default();
        for (key, value) in [
            ("background", json!(true)),
            ("timeout_ms", json!(1)),
            ("sudo", json!(true)),
        ] {
            let mut args = json!({ "command": "touch ran", "detach": true });
            args[key] = value;
            let out = run(&bash, &ctx, args).await;
            assert!(
                out.is_error && out.text.contains("detach cannot be combined"),
                "{}",
                out.text
            );
        }
        assert!(!ctx.cwd.join("ran").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detach_refuses_a_launch_during_shutdown() {
        let (_d, ctx) = fixture();
        let bash = Bash::default();
        let scope = crate::process::Scope::new();
        scope.close();
        let out = scope
            .enter(run(
                &bash,
                &ctx,
                json!({ "command": "touch ran", "detach": true }),
            ))
            .await;
        assert!(
            out.is_error && out.text.contains("shutting down"),
            "{}",
            out.text
        );
        assert!(!ctx.cwd.join("ran").exists());
    }

    /// A supervised command is not spawned through `prefer`; building it
    /// still ranks a bruh started at its children's score below them.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_supervised_command_lowers_a_nested_bruh_below_it() {
        if !crate::process::oom::at_childrens_score(
            "tools::bash::tests::a_supervised_command_lowers_a_nested_bruh_below_it",
        ) {
            return;
        }
        let score = || std::fs::read_to_string("/proc/self/oom_score_adj").unwrap();
        assert_eq!(score().trim(), "1000");
        let dir = tempfile::tempdir().unwrap();
        let _ = shell_launcher(&tokio::process::Command::new("true"), Some(dir.path()));
        assert_eq!(
            score().trim(),
            crate::process::oom::NESTED_SCORE.to_string()
        );
    }

    #[test]
    fn sigkill_is_named_as_a_signal_and_as_a_shell_status() {
        assert_eq!(
            exit_label(None, Some(libc::SIGKILL), 0),
            "killed by SIGKILL"
        );
        assert_eq!(
            exit_label(Some(137), None, 0),
            "exit 137, killed by SIGKILL"
        );
        assert_eq!(
            exit_label(None, Some(libc::SIGSEGV), 0),
            "killed by SIGSEGV"
        );
        assert_eq!(exit_label(Some(3), None, 0), "exit 3");
    }

    #[test]
    fn oom_kills_while_it_ran_say_it_likely_ran_out_of_memory() {
        assert_eq!(
            exit_label(None, Some(libc::SIGKILL), 1),
            "killed by SIGKILL; likely out of memory: the kernel's OOM killer killed 1 process \
             while it ran"
        );
        assert_eq!(
            exit_label(Some(2), None, 3),
            "exit 2; likely out of memory: the kernel's OOM killer killed 3 processes while it ran"
        );
    }

    /// SIGKILL, what the OOM killer sends, is named: the shell itself killed,
    /// and a command it ran killed (status 137).
    #[tokio::test]
    async fn a_command_killed_by_sigkill_says_so() {
        let (_d, ctx) = fixture();
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "echo before; kill -9 $$" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text.starts_with("before\n(killed by SIGKILL"),
            "{}",
            out.text
        );

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "sh -c 'kill -9 $$'" }),
        )
        .await;
        assert!(out.is_error);
        // bash says `Killed` on stderr; the ending names the signal.
        assert!(
            out.text.ends_with("\n(exit 137, killed by SIGKILL)"),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn a_nonzero_exit_is_an_error_carrying_the_code() {
        let (_d, ctx) = fixture();

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "echo out; exit 3" }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("out"), "{}", out.text);
        assert!(out.text.contains("exit 3"), "{}", out.text);
    }

    /// The model reads one stream with an exit footer; code gets the status
    /// and the two streams apart, a nonzero exit as data, stdout unparsed.
    #[tokio::test]
    async fn code_receives_the_exit_status_and_both_streams_apart() {
        let (_d, ctx) = fixture();
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "echo out; echo err >&2; exit 3" }),
        )
        .await;
        assert!(out.is_error);
        assert_eq!(out.text, "out\nerr\n(exit 3)");
        assert_eq!(
            check_shell_ids(out).code_value(false),
            Ok(json!({"exitCode": 3, "stdout": "out\n", "stderr": "err\n"}))
        );

        let out = run(&Bash::default(), &ctx, json!({ "command": "printf '{\"a\":1}'" })).await;
        assert!(!out.is_error);
        assert_eq!(
            check_shell_ids(out).code_value(false),
            Ok(json!({"exitCode": 0, "stdout": "{\"a\":1}", "stderr": ""}))
        );
    }

    /// No exit status, no result for code: a timeout stays a failure.
    #[tokio::test]
    async fn a_timeout_is_a_failure_for_code() {
        let (_d, ctx) = fixture();
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "echo started; sleep 5", "timeout_ms": 200 }),
        )
        .await;
        assert!(out.is_error);
        assert_eq!(out.shell_exit, None);
        let error = out.code_value(false).unwrap_err();
        assert!(error.contains("timed out"), "{error}");
    }

    /// A stream past the cap reaches code as its head and the path of a file
    /// holding that stream alone; the model's file still holds both.
    #[tokio::test]
    async fn a_spilled_stream_keeps_a_file_of_its_own() {
        let (_d, ctx) = fixture();
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "head -c 100000 /dev/zero | tr '\\0' a; echo; echo small >&2; exit 2" }),
        )
        .await;
        assert!(out.is_error);
        let value = out.code_value(false).unwrap();
        assert_eq!(value["exitCode"], 2);
        assert_eq!(value["stderr"], "small\n");
        let stdout = value["stdout"].as_str().unwrap();
        let marker = "full output saved on the controller to ";
        let at = stdout.rfind(marker).unwrap() + marker.len();
        assert!(
            stdout.contains(&format!("[truncated: {MAX_BYTES} of 100001 bytes shown;")),
            "{}",
            &stdout[MAX_BYTES..]
        );
        let own = std::path::PathBuf::from(stdout[at..].trim_end_matches(']'));
        assert_eq!(
            std::fs::read_to_string(&own).unwrap(),
            format!("{}\n", "a".repeat(100_000))
        );
        let at = out.text.rfind(marker).unwrap() + marker.len();
        let both = std::path::PathBuf::from(out.text[at..].trim_end_matches(']'));
        assert_ne!(own, both);
        assert!(
            std::fs::read_to_string(&both)
                .unwrap()
                .ends_with("a\nsmall\n(exit 2)\n")
        );
        let _ = std::fs::remove_file(own);
        let _ = std::fs::remove_file(both);
    }

    fn pipe_watch_supported() -> bool {
        std::process::Command::new("bash")
            .args([
                "-c",
                r#"(( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 402 )) && [[ -n "${BASHPID:-}" ]]"#,
            ])
            .status()
            .unwrap()
            .success()
    }

    /// A pipeline's status is its last command's, so a crash before `| tail`
    /// would otherwise pass for success.
    #[tokio::test]
    async fn a_pipeline_stage_killed_by_a_signal_is_reported() {
        let (_d, ctx) = fixture();

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "sh -c 'echo printed; kill -SEGV $$' | tail -1; echo rc=$?" }),
        )
        .await;

        assert!(!out.is_error, "the exit status is unchanged: {}", out.text);
        assert_eq!(
            out.text.starts_with(
                "(a command in a pipeline ended with a signal's status: command 1 of 2, status 139 (SIGSEGV). "
            ),
            pipe_watch_supported(),
            "{}",
            out.text
        );
        assert!(out.text.ends_with("printed\nrc=0\n"), "{}", out.text);
    }

    #[tokio::test]
    async fn the_last_pipeline_is_checked_and_the_exit_note_stays_last() {
        let (_d, ctx) = fixture();

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "echo out; sh -c 'kill -ABRT $$' | cat | cat; exit 3" }),
        )
        .await;
        assert!(out.is_error);
        assert_eq!(
            out.text
                .starts_with("(a command in a pipeline ended with a signal's status: command 1 of 3, status 134 (SIGABRT)"),
            pipe_watch_supported(),
            "{}",
            out.text
        );
        assert!(out.text.ends_with("out\n(exit 3)"), "{}", out.text);

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "echo out; sh -c 'kill -TERM $$' | cat" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            out.text.contains("status 143 (SIGTERM)"),
            pipe_watch_supported(),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn a_reader_that_stops_early_and_a_plain_failure_are_not_reported() {
        let (_d, ctx) = fixture();

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "yes | head -1; false | cat; sh -c 'exit 7' | cat" }),
        )
        .await;

        assert_eq!(out.text, "y\n");
    }

    #[tokio::test]
    async fn a_stage_killed_on_every_iteration_is_reported_once() {
        let (_d, ctx) = fixture();

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "for i in 1 2 3; do sh -c 'kill -SEGV $$' | cat; done; echo done" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            out.text.matches("SIGSEGV").count(),
            usize::from(pipe_watch_supported()),
            "{}",
            out.text
        );
        assert!(out.text.ends_with("done\n"), "{}", out.text);
    }

    /// The watch is a DEBUG and an EXIT trap; what the command sees of its own
    /// shell must not change.
    #[tokio::test]
    async fn the_pipeline_watch_leaves_the_shell_as_it_was() {
        let (_d, ctx) = fixture();

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "set -u; echo foo bar; echo \"$_\"; false | true; echo \"${PIPESTATUS[*]} $?\"; false; echo $?" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "foo bar\nbar\n1 0 0\n1\n");

        // Its own commands are not traced into the output.
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "set -x; echo a | cat" }),
        )
        .await;
        assert!(!out.text.contains("__bruh"), "{}", out.text);
        assert_eq!(out.text.matches("+ ").count(), 2, "{}", out.text);

        // A tight loop outlives the watch, which stops after its first commands
        // but still checks the last pipeline.
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "i=0; while (( i < 5000 )); do i=$((i+1)); done; echo $i; sh -c 'kill -SEGV $$' | cat" }),
        )
        .await;
        assert_eq!(
            out.text.contains("(SIGSEGV)"),
            pipe_watch_supported(),
            "{}",
            out.text
        );
        assert!(out.text.ends_with("5000\n"), "{}", out.text);
    }

    /// Found in review: a `local i` cannot shadow a readonly `i`, and under
    /// `set -e` the failure stopped the command.
    #[tokio::test]
    async fn the_watch_uses_no_name_the_command_may_own() {
        let (_d, ctx) = fixture();
        for command in [
            "readonly i=0 s=0 n=0 v=0 c=0; set -e; : | cat; echo marker",
            "readonly n=20; set -u; printf foo | cat; echo; echo marker",
        ] {
            let out = run(&Bash::default(), &ctx, json!({ "command": command })).await;
            assert!(!out.is_error, "{command}: {}", out.text);
            assert!(out.text.ends_with("marker\n"), "{command}: {}", out.text);
        }
    }

    /// Bash must finish its command when the watch cannot open or write a file.
    #[tokio::test]
    async fn the_pipeline_watch_fails_open_at_shell_resource_limits() {
        let (_d, ctx) = fixture();
        for command in [
            "set -e; ulimit -c 0; ulimit -f 0; sh -c 'exit 139' | cat; echo marker",
            r#"set -e; ulimit -n 3; test "$_" = 3; : previous; test "$_" = previous; for ((i=0;i<2000;i++)); do :; done; echo marker"#,
        ] {
            let out = run(&Bash::default(), &ctx, json!({ "command": command })).await;
            assert!(!out.is_error, "{command}: {}", out.text);
            assert!(
                out.text.lines().any(|line| line == "marker"),
                "{command}: {}",
                out.text
            );
            assert!(
                !out.text.contains(PIPE_NOTE_START),
                "{command}: {}",
                out.text
            );
            // One warning to disarm DEBUG and one more from EXIT.
            assert!(out.text.matches("/dev/null").count() <= 2, "{}", out.text);
        }
    }

    #[tokio::test]
    async fn the_watch_does_not_use_a_limited_function_frame() {
        let (_d, ctx) = fixture();
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "set -T; FUNCNEST=1; f(){ true | true; echo marker; }; f" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "marker\n");
    }

    #[tokio::test]
    async fn pipefail_and_a_trap_already_set_are_respected() {
        let (_d, ctx) = fixture();

        // Under pipefail the status itself shows the death; no note.
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "set -o pipefail; sh -c 'kill -SEGV $$' | cat" }),
        )
        .await;
        assert!(out.is_error, "{}", out.text);
        assert!(
            !out.text.contains("a command in a pipeline"),
            "{}",
            out.text
        );

        // A trap set before the watch is kept rather than replaced.
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            "trap 'echo kept' EXIT\n{}echo body",
            pipe_watch(&dir.path().join("log"))
        );
        let shell = std::process::Command::new("bash")
            .arg("-c")
            .arg(script)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&shell.stdout), "body\nkept\n");

        // Without BASHPID (bash before 4.0) the watch must not stop a
        // `set -u` command.
        let script = format!(
            "unset BASHPID\n{}set -u; : | cat; echo marker",
            pipe_watch(&dir.path().join("log"))
        );
        let shell = std::process::Command::new("bash")
            .arg("-c")
            .arg(script)
            .output()
            .unwrap();
        assert!(shell.status.success(), "{shell:?}");
        assert_eq!(String::from_utf8_lossy(&shell.stdout), "marker\n");

        // The command's own EXIT trap replaces the watch's, and runs.
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "trap 'echo cleanup' EXIT; echo body" }),
        )
        .await;
        assert_eq!(out.text, "body\ncleanup\n");
    }

    #[test]
    fn output_shape_skips_the_pipe_note() {
        let note = pipe_note("1 2 139 SEGV").unwrap();
        assert_eq!(
            output_shape(&format!("{note}\n(no output)"), false),
            (0, None)
        );
        assert_eq!(
            output_shape(&format!("{note}\n(exit 3, no output)"), true),
            (0, Some(3))
        );
        assert_eq!(
            output_shape(&format!("{note}\na\nb\n(exit 2)"), true),
            (2, Some(2))
        );
    }

    #[test]
    fn the_pipe_note_reads_what_the_shell_recorded() {
        assert_eq!(pipe_note(""), None);
        let many =
            pipe_note("1 2 139 SEGV\n1 3 134 ABRT\n2 3 143 TERM\n1 4 137 KILL\n1 5 135 BUS\n")
                .unwrap();
        assert!(many.contains("(SIGTERM); and 2 more."), "{many}");
        assert!(many.len() < 400, "{many}");
        assert_eq!(pipe_note("garbage\n"), None);
        assert_eq!(
            pipe_note("1 2 139 SEGV\n1 2 139 SEGV\n2 3 200\n").as_deref(),
            Some(
                "(a command in a pipeline ended with a signal's status: command 1 of 2, status 139 \
                 (SIGSEGV); command 2 of 3, status 200 (signal 72). Status 128+N is how bash \
                 reports death by signal N. A pipeline's exit status, and $?, are its last \
                 command's, so this does not show in them)"
            )
        );
    }

    #[tokio::test]
    async fn stderr_is_merged_into_the_output() {
        let (_d, ctx) = fixture();

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "echo o; echo e >&2" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains('o'), "{}", out.text);
        assert!(out.text.contains('e'), "{}", out.text);
    }

    #[tokio::test]
    async fn the_running_operation_gets_a_live_copy_of_each_stream() {
        use crate::task::output::{Output, Stream};
        let (_d, ctx) = fixture();
        let live = Output::new();
        let out = live
            .scope(run(
                &Bash::default(),
                &ctx,
                json!({ "command": "echo o; sleep 0.1; echo e >&2" }),
            ))
            .await;
        assert!(!out.is_error, "{}", out.text);
        // The pipes are read side by side, so only each stream's own content
        // has an order.
        let read = live.read(0);
        let of = |stream| -> String {
            read.chunks
                .iter()
                .filter(|chunk| chunk.stream == stream)
                .map(|chunk| chunk.text.as_str())
                .collect()
        };
        assert_eq!(of(Stream::Stdout), "o\n");
        assert_eq!(of(Stream::Stderr), "e\n");
        assert_eq!(read.end, 4);
    }

    #[tokio::test]
    async fn massive_output_keeps_its_start_and_end_interleaved_and_bounded() {
        use crate::task::output::{HEAD, Output, Stream, TAIL};
        let (_d, ctx) = fixture();
        let live = Output::new();
        // About 3 MiB: a stdout line each, a stderr line every hundredth.
        let script = "awk 'BEGIN { for (i = 1; i <= 200000; i++) { printf \"out %06d\\n\", i; \
                      if (i % 100 == 0) { printf \"err %06d\\n\", i > \"/dev/stderr\"; fflush(\"/dev/stderr\") } } }'";
        // Which pipe is read first at any moment is up to the scheduler, so
        // this asserts bounds and each stream's content, never their order.
        let out = live
            .scope(run(&Bash::default(), &ctx, json!({ "command": script })))
            .await;
        assert!(!out.is_error, "{}", out.text);
        let read = live.read(0);
        let total = 200_000 * 11 + 2_000 * 11;
        assert_eq!(read.end, total as u64);
        let kept: usize = read.chunks.iter().map(|c| c.text.len()).sum();
        assert_eq!(kept, HEAD + TAIL);
        let stream = |stream| -> String {
            read.chunks
                .iter()
                .filter(|c| c.stream == stream)
                .map(|c| c.text.as_str())
                .collect()
        };
        let out = stream(Stream::Stdout);
        // stdout's first bytes are in the head and its last in the tail:
        // stderr is too small to push either out.
        assert!(out.starts_with("out 000001\nout 000002\n"), "{}", &out[..40]);
        assert!(out.ends_with("out 200000\n"), "{}", &out[out.len() - 40..]);
        // Exactly one gap, after the head.
        let gaps: Vec<usize> = read
            .chunks
            .windows(2)
            .enumerate()
            .filter(|(_, w)| w[1].offset != w[0].offset + w[0].text.len() as u64)
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(gaps.len(), 1);
        let (head, tail) = read.chunks.split_at(gaps[0]);
        // Each stream's kept lines, on either side of the gap, are whole lines
        // in the order written with none lost: stdout counts by one, stderr by
        // a hundred. A line cut at the gap is not one of them.
        let lines = |chunks: &[crate::task::output::Chunk], stream, prefix: &str| -> Vec<u32> {
            let text: String = chunks
                .iter()
                .filter(|c| c.stream == stream)
                .map(|c| c.text.as_str())
                .collect();
            text.split('\n')
                .filter_map(|line| line.strip_prefix(prefix))
                .filter(|n| n.len() == 6)
                .map(|n| n.parse().unwrap())
                .collect()
        };
        for (stream, prefix, step) in [(Stream::Stdout, "out ", 1), (Stream::Stderr, "err ", 100)] {
            let (before, after) = (lines(head, stream, prefix), lines(tail, stream, prefix));
            for kept in [&before, &after] {
                assert!(kept.windows(2).all(|w| w[1] == w[0] + step), "{prefix}{kept:?}");
                assert!(kept.iter().all(|n| n % step == 0 && *n <= 200_000), "{prefix}{kept:?}");
            }
            if let (Some(last), Some(first)) = (before.last(), after.first()) {
                assert!(last < first, "{prefix}{last} then {first}");
            }
        }
        // Which pipe is read last is up to the scheduler; whenever stderr is
        // in the kept tail at all, its own end is there too.
        let err_tail = lines(tail, Stream::Stderr, "err ");
        if !err_tail.is_empty() {
            assert_eq!(err_tail.last(), Some(&200_000), "{err_tail:?}");
        }
    }

    #[tokio::test]
    async fn silence_is_reported_rather_than_returned_empty() {
        let (_d, ctx) = fixture();

        // An empty tool result reads to the model as a broken tool.
        let out = run(&Bash::default(), &ctx, json!({ "command": "true" })).await;
        assert!(!out.is_error);
        assert_eq!(out.text, "(no output)");

        let out = run(&Bash::default(), &ctx, json!({ "command": "exit 1" })).await;
        assert!(out.is_error);
        assert_eq!(out.text, "(exit 1, no output)");
    }

    #[tokio::test]
    async fn exploration_is_presented_as_what_it_read_with_its_real_output_shape() {
        let (_d, ctx) = fixture();
        std::fs::write(ctx.cwd.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let cwd = ctx.cwd.display().to_string();
        let args = json!({ "command": format!("cd {cwd} && sed -n '2,3p' a.txt") });
        let out = run(&Bash::default(), &ctx, args.clone()).await;

        let Some(ToolPresentation::Command(shown)) = Bash::default().render(&args, &out) else {
            panic!("not presented as a command");
        };
        assert_eq!(shown.shell.cd.as_deref(), Some(cwd.as_str()));
        assert_eq!(
            shown.shell.actions,
            [bruh_shell::Action::Read {
                path: "a.txt".into(),
                lines: Some("2-3".into()),
            }]
        );
        assert_eq!((shown.output_lines, shown.exit), (2, None));
    }

    #[tokio::test]
    async fn a_search_that_finds_nothing_keeps_its_exit_status() {
        let (_d, ctx) = fixture();
        let args = json!({ "command": "grep -rn nothing-here-at-all ." });
        let out = run(&Bash::default(), &ctx, args.clone()).await;
        assert!(out.is_error, "{}", out.text);

        let Some(ToolPresentation::Command(shown)) = Bash::default().render(&args, &out) else {
            panic!("a failed search is still a search");
        };
        assert_eq!((shown.output_lines, shown.exit), (0, Some(1)));
    }

    #[test]
    fn a_plain_command_is_left_as_written() {
        let args = json!({ "command": "cargo test" });
        assert_eq!(Bash::default().render(&args, &Done::ok("ok")), None);
    }

    #[test]
    fn output_shape_reads_the_notes_this_tool_writes() {
        assert_eq!(output_shape("(no output)", false), (0, None));
        assert_eq!(output_shape("a\nb\n", false), (2, None));
        assert_eq!(output_shape("(exit 1, no output)", true), (0, Some(1)));
        assert_eq!(output_shape("a\nb\n(exit 2)", true), (2, Some(2)));
        // A code with an explanation after it, and a signal instead of one.
        assert_eq!(
            output_shape("a\nKilled\n(exit 137, killed by SIGKILL)", true),
            (2, Some(137))
        );
        assert_eq!(
            output_shape(
                "a\n(exit 101; likely out of memory: the kernel's OOM killer killed 1 process \
                 while it ran)",
                true
            ),
            (1, Some(101))
        );
        assert_eq!(
            output_shape("(exit 137, killed by SIGKILL, no output)", true),
            (0, Some(137))
        );
        assert_eq!(output_shape("a\n(killed by SIGKILL)", true), (1, None));
        assert_eq!(
            output_shape("a\nb\n\n[truncated: 4 of 9 bytes shown]", false),
            (2, None)
        );
        assert_eq!(
            output_shape(
                "a\nb\n\n[truncated: 4 of 9 bytes shown; full output saved on the controller to /tmp/bruh-bash-x.txt]",
                false
            ),
            (2, None)
        );
        assert_eq!(
            output_shape("a\nb\n(timed out after 5ms and was stopped)", true),
            (2, None)
        );
        assert_eq!(
            output_shape("(timed out after 5ms and was stopped, no output)", true),
            (0, None)
        );
    }

    #[tokio::test]
    async fn a_timeout_is_an_error_not_a_hang() {
        let (_d, ctx) = fixture();

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "sleep 30", "timeout_ms": 150 }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("timed out"), "{}", out.text);
    }

    #[tokio::test]
    async fn a_timeout_keeps_what_the_command_printed_and_stops_what_it_started() {
        let (d, ctx) = fixture();
        let marker = d.path().join("still-running");

        let out = run(
            &Bash::default(),
            &ctx,
            json!({
                // Output on both streams, then a child that would outlive the
                // shell, then a wait the timeout ends.
                "command": format!(
                    "echo building; echo warning >&2; (sleep 4; touch {}) & sleep 30",
                    marker.display()
                ),
                // Long enough for a shell to start and print on a slow CI runner.
                "timeout_ms": 2000
            }),
        )
        .await;

        assert!(out.is_error);
        assert_eq!(
            out.text, "building\nwarning\n(timed out after 2000ms and was stopped)",
            "the output so far, then why it ended"
        );
        // The background child was in the group, so it was stopped too.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(
            !marker.exists(),
            "a child of the timed-out command kept running"
        );
    }

    #[tokio::test]
    async fn a_silent_timeout_says_it_had_no_output() {
        let (_d, ctx) = fixture();
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "sleep 30", "timeout_ms": 150 }),
        )
        .await;
        assert_eq!(
            out.text,
            "(timed out after 150ms and was stopped, no output)"
        );
    }

    // macOS has no setsid(1) to leave the group with.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_timeout_whose_pipes_stay_open_is_abandoned_after_the_drain() {
        let (dir, ctx) = fixture();
        let pidfile = dir.path().join("escaped.pid");
        let started = std::time::Instant::now();
        // setsid leaves the group, and the escaped sleep keeps stdout open.
        // It outlives any bound a loaded machine could need by far, so the
        // bound below tells "abandoned after the drain" from "waited for it"
        // however slow the run.
        let out = run(
            &Bash::default(),
            &ctx,
            // Long enough for setsid to have started on a slow CI runner.
            json!({
                "command": format!("setsid sleep 300 & echo $! > {}; sleep 30", pidfile.display()),
                "timeout_ms": 5000,
            }),
        )
        .await;
        if let Ok(pid) = std::fs::read_to_string(&pidfile) {
            unsafe { libc::kill(pid.trim().parse().unwrap_or(0), libc::SIGKILL) };
        }
        assert!(out.is_error);
        assert!(
            out.text.starts_with("(timed out after 5000ms"),
            "{}",
            out.text
        );
        assert!(out.text.contains("left its process group"), "{}", out.text);
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "waited for the escaped process"
        );
    }

    // Only Linux can tell what still holds a command's output (spool::held,
    // from /proc); macOS does not notice what a finished command left running.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_finished_command_returns_and_leaves_what_it_started_running() {
        let (dir, ctx) = fixture();
        let pidfile = dir.path().join("server.pid");
        let started = std::time::Instant::now();
        // The server keeps stdout: the shell exits, the pipe stays open.
        let out = run(
            &Bash::default(),
            &ctx,
            json!({
                // The server outlives any bound a loaded machine could need,
                // so the one below cannot mistake slowness for waiting.
                "command": format!(
                    "echo starting; sleep 300 & echo $! > {}; echo started",
                    pidfile.display()
                ),
                "timeout_ms": 200_000,
            }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.starts_with("starting\nstarted"), "{}", out.text);
        assert!(out.text.contains("it was left running"), "{}", out.text);
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "waited for it"
        );
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Still alive: the call did not stop it.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "the server was stopped");
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    #[tokio::test]
    async fn a_command_that_closes_its_output_is_not_held_for_the_drain() {
        let (_d, ctx) = fixture();
        let started = std::time::Instant::now();
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "sleep 30 >/dev/null 2>&1 & echo ok", "timeout_ms": 20_000 }),
        )
        .await;
        // Held for the drain, the result would say the sleep was left running
        // (the drain timing out is what notices it). The time bound only has
        // to tell the quick path from the 30 s the sleep holds on.
        assert_eq!(out.text, "ok\n");
        assert!(
            started.elapsed() < Duration::from_secs(25),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn stdin_is_closed_so_a_reader_cannot_wedge_the_agent() {
        let (_d, ctx) = fixture();

        // With an inherited stdin this blocks forever.
        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "cat", "timeout_ms": 5000 }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "(no output)");
    }

    #[tokio::test]
    async fn output_is_capped() {
        let (_d, ctx) = fixture();

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": format!("yes x | head -c {}", MAX_BYTES * 2) }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("truncated"), "output was not capped");
        assert!(out.text.len() < MAX_BYTES + 200);

        // The rest is on the controller, not discarded.
        let marker = "full output saved on the controller to ";
        let at = out.text.rfind(marker).expect("a saved path") + marker.len();
        let path = std::path::PathBuf::from(out.text[at..].trim_end_matches(']'));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved.len(), MAX_BYTES * 2);
        assert!(saved.starts_with("x\nx\n"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn sudo_is_advertised_only_with_an_elevation_backend() {
        let plain = Bash::default().definition();
        assert!(plain.parameters["properties"].get("sudo").is_none());

        let elevated = Bash::with_elevation(Elevation {
            program: "/usr/bin/env".into(),
            args: Vec::new(),
            shell: "/bin/bash".into(),
        })
        .definition();
        assert_eq!(elevated.parameters["properties"]["sudo"]["type"], "boolean");
    }

    #[tokio::test]
    async fn sudo_is_rejected_when_it_was_not_advertised() {
        let (_d, ctx) = fixture();

        let out = run(
            &Bash::default(),
            &ctx,
            json!({ "command": "true", "sudo": true }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("not available"), "{}", out.text);
    }

    #[tokio::test]
    async fn runaway_output_is_bounded_without_waiting_for_timeout() {
        let mut cmd = tokio::process::Command::new("bash");
        cmd.args(["-c", "yes runaway-line"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().unwrap();
        let group = crate::process::Group::adopt(child.id());
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let done = tokio::time::timeout(
            Duration::from_secs(5),
            run_bounded(
                Waiter::Child(child),
                group,
                stdout,
                stderr,
                Some(Duration::from_secs(60)),
                None,
                256 * 1024,
                None,
            ),
        )
        .await
        .expect("runaway command must stop when spill limit is reached");

        assert!(done.is_error);
        assert!(done.text.contains("output exceeded"), "{}", done.text);
        assert!(done.text.len() < MAX_BYTES + 512);
        let marker = "captured prefix saved on the controller to ";
        if let Some(at) = done.text.rfind(marker) {
            let path =
                std::path::PathBuf::from(done.text[at + marker.len()..].trim_end_matches(']'));
            let meta = std::fs::metadata(&path).unwrap();
            assert!(meta.len() <= 256 * 1024 + 64);
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn split_utf8_across_spilled_stdout_and_stderr_preserves_output() {
        let (_d, ctx) = fixture();
        let out = run(
            &Bash::default(),
            &ctx,
            json!({
                "command": "python3 -c \"import sys; sys.stdout.write('🦀' * 30000); sys.stderr.write('err-tail\\n')\""
            }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("[truncated:"), "{}", out.text);
        let marker = "full output saved on the controller to ";
        let at = out.text.rfind(marker).unwrap() + marker.len();
        let path = std::path::PathBuf::from(out.text[at..].trim_end_matches(']'));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.starts_with(&"🦀".repeat(100)));
        assert!(saved.ends_with("err-tail\n"));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_broker_error_is_not_an_attested_shell_exit() {
        let (_d, ctx) = fixture();
        let out = run(&Bash::default(), &ctx, json!({"command": "exit 126"})).await;
        assert_eq!(out.text, "(exit 126, no output)");
        assert_eq!(
            out.shell_exit,
            Some(ShellExit::Known(std::num::NonZeroU32::new(126).unwrap()))
        );
        let broker = Bash::with_elevation(Elevation {
            program: "/bin/bash".into(),
            args: vec!["-c".into(), "exit 126".into()],
            shell: "/bin/bash".into(),
        });
        let out = run(&broker, &ctx, json!({"command": "true", "sudo": true})).await;
        assert_eq!(out.text, "(exit 126, no output)");
        assert_eq!(out.shell_exit, None);
        assert_eq!(out.code_value(false), Err("(exit 126, no output)".into()));
    }

    /// An elevated command runs in the working directory, and does not rely on
    /// the broker to arrange that.
    ///
    /// This is a regression test with a story. The elevation was configured with
    /// pkexec's `--keep-cwd`, which exists only in polkit 0.118 and later; on
    /// Ubuntu 22.04's 0.105 pkexec reads it as the *program name* and answers
    /// "Cannot run program --keep-cwd: No such file or directory". Every
    /// elevated command failed, and it cost an OSWorld task. `/usr/bin/env`
    /// stands in for the broker here — it does not change the directory, so this
    /// test only passes if the shell is told to.
    #[tokio::test]
    async fn an_elevated_command_runs_in_the_working_directory() {
        let (dir, ctx) = fixture();
        let bash = Bash::with_elevation(Elevation {
            program: "/usr/bin/env".into(),
            args: Vec::new(),
            shell: "/bin/bash".into(),
        });

        let out = run(&bash, &ctx, json!({ "command": "pwd", "sudo": true })).await;

        assert!(!out.is_error, "{}", out.text);
        let want = dir.path().canonicalize().expect("the fixture directory");
        assert_eq!(
            out.text.trim(),
            want.to_string_lossy(),
            "an elevated command ran somewhere else"
        );
    }

    /// A working directory with a quote in it is still one shell word.
    #[tokio::test]
    async fn a_directory_needing_quoting_survives_elevation() {
        assert_eq!(quoted(std::path::Path::new("/tmp/plain")), "'/tmp/plain'");
        assert_eq!(
            quoted(std::path::Path::new("/tmp/it's here")),
            "'/tmp/it'\\''s here'"
        );
        assert_eq!(
            quoted(std::path::Path::new("/tmp/a b; rm -rf /")),
            "'/tmp/a b; rm -rf /'"
        );
    }

    #[tokio::test]
    async fn an_elevated_command_does_not_use_the_detected_user_path() {
        let (_d, ctx) = fixture();
        let bash = Bash::with_elevation(Elevation {
            program: "/usr/bin/env".into(),
            args: Vec::new(),
            shell: "/bin/bash".into(),
        })
        .with_path(Some(OsString::from("/user-writable/bin:/bin")));

        let out = run(
            &bash,
            &ctx,
            json!({ "command": "printf %s \"$PATH\"", "sudo": true }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert!(!out.text.contains("/user-writable/bin"), "{}", out.text);
    }

    #[tokio::test]
    async fn elevated_commands_are_foreground_only() {
        let (_d, ctx) = fixture();
        let bash = Bash::with_elevation(Elevation {
            program: "/usr/bin/env".into(),
            args: Vec::new(),
            shell: "/bin/bash".into(),
        });

        let out = run(
            &bash,
            &ctx,
            json!({ "command": "true", "sudo": true, "background": true }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("background"), "{}", out.text);
    }

    #[tokio::test]
    async fn elevation_backend_runs_the_entire_shell_command() {
        let (_d, ctx) = fixture();
        // `env` is a harmless stand-in for pkexec: it executes the shell and
        // arguments that follow it without changing their shape.
        let bash = Bash::with_elevation(Elevation {
            program: "/usr/bin/env".into(),
            args: Vec::new(),
            shell: "/bin/bash".into(),
        });

        let out = run(
            &bash,
            &ctx,
            json!({ "command": "printf elevated", "sudo": true }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "elevated");
    }

    #[tokio::test]
    async fn rejects_malformed_arguments() {
        let (_d, ctx) = fixture();

        let out = run(&Bash::default(), &ctx, json!({ "cmd": "echo hi" })).await;

        assert!(out.is_error);
        assert!(out.text.contains("bad arguments"), "{}", out.text);
    }

    /// Run a call of the agent whose journal is `journal`, as it runs inside one.
    async fn call(journal: &Path, id: &str, ctx: &ToolCtx, args: serde_json::Value) -> Done {
        crate::process::Journal::new(Some(journal))
            .with_call(id)
            .enter(run(&Bash::default(), ctx, args))
            .await
    }

    /// #114 (F6): a command whose durable spool cannot be created is not run.
    /// Run unsupervised, it would be run a second time after a restart: its
    /// call is journaled as started, and no spool says it ran.
    #[tokio::test]
    async fn a_command_without_its_durable_spool_is_not_run() {
        let (dir, ctx) = fixture();
        // A regular file in place of a directory *above* the spool returns
        // NotADirectory, not the separate AlreadyExists collision error.
        let parent = dir.path().join("not-a-directory");
        std::fs::write(&parent, "").unwrap();
        let journal = parent.join("session.jsonl");
        let marker = dir.path().join("ran");
        let out = call(&journal, "c1", &ctx, json!({ "command": "touch ran" })).await;
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("was not run"), "{}", out.text);
        assert!(!marker.exists(), "the command ran without its spool");
    }

    fn spool_of(journal: &Path, id: &str) -> PathBuf {
        journal
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .join(format!(
                "{}.calls",
                journal.file_name().unwrap().to_string_lossy()
            ))
            .join(crate::spool::dir_name(id))
    }

    async fn eventually(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn pgid_of(spool: &Path) -> i32 {
        std::fs::read_to_string(spool.join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// Start a supervisor for `command` the way a bruh that has since exited
    /// did: in its own group, owned by no one.
    fn start_orphan(spool: &Path, command: &str, cwd: &Path) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let inner = bash_script_command(Some(spool));
        let script = script_source(&supervised_script(command, spool)).unwrap();
        let mut cmd = shell_launcher(&inner, Some(spool)).into_std();
        cmd.current_dir(cwd)
            .stdin(script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        cmd.spawn().unwrap()
    }

    #[tokio::test]
    async fn a_reattached_call_returns_its_recorded_result_without_running_again() {
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        let args = json!({ "command": "echo ran >> counter; echo out; echo err >&2; exit 3" });

        let first = call(&journal, "call-1", &ctx, args.clone()).await;
        assert!(first.is_error);
        assert_eq!(first.text, "out\nerr\n(exit 3)");
        assert_eq!(read(&ctx, "counter"), "ran\n");
        let spool = spool_of(&journal, "call-1");
        assert_eq!(std::fs::read_to_string(spool.join("exit")).unwrap(), "3\n");
        assert_eq!(
            std::fs::read_to_string(spool.join("stdout")).unwrap(),
            "out\n"
        );
        assert_eq!(
            std::fs::read_to_string(spool.join("stderr")).unwrap(),
            "err\n"
        );

        // The same call again, as recovery makes it: the recorded result.
        let again = call(&journal, "call-1", &ctx, args.clone()).await;
        assert_eq!(again.text, first.text);
        assert_eq!(again.shell_exit, first.shell_exit);
        assert_eq!(again.value, first.value);
        assert_eq!(read(&ctx, "counter"), "ran\n", "it ran a second time");

        // Another call is another command.
        let other = call(&journal, "call-2", &ctx, args).await;
        assert_eq!(other.text, first.text);
        assert_eq!(read(&ctx, "counter"), "ran\nran\n");
    }

    #[tokio::test]
    async fn a_background_command_outlives_the_collection_of_its_calls_spool() {
        use crate::tool::Tool as _;
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        let scope = || crate::process::Journal::new(Some(&journal)).with_call("bg");
        let args = json!({
            "command": "while [ ! -e release ]; do sleep 0.02; done; echo finished",
            "background": true
        });
        let ToolOut::Deferred(pending) = scope().enter(Bash::default().run(args, &ctx)).await
        else {
            panic!("a background command is deferred");
        };
        let task = tokio::spawn(scope().enter(pending));
        // The receipt is journaled at once, and the agent then collects the
        // call's spool, while the command is still starting or running.
        for _ in 0..20 {
            crate::spool::collect(&journal, &["bg".to_string()]);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !spool_of(&journal, "bg").exists(),
            "it used the call's spool"
        );
        std::fs::write(ctx.cwd.join("release"), "").unwrap();
        let done = tokio::time::timeout(Duration::from_secs(20), task)
            .await
            .expect("the command never finished")
            .unwrap();
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(done.text, "finished\n");
    }

    #[tokio::test]
    async fn a_reattached_call_waits_for_a_command_that_is_still_running() {
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        let spool = spool_of(&journal, "slow");
        std::fs::create_dir_all(spool.parent().unwrap()).unwrap();
        let handle = crate::spool::Spool::for_call(
            &crate::process::Journal::new(Some(&journal)).with_call("slow"),
        )
        .unwrap();
        handle.prepare().unwrap();
        let mut supervisor = start_orphan(
            &spool,
            "echo ran >> counter; echo first; sleep 1; echo second; exit 4",
            &ctx.cwd,
        );
        eventually("the command never started", || {
            spool.join("pid").exists()
                && std::fs::read_to_string(spool.join("stdout")).is_ok_and(|s| s == "first\n")
        })
        .await;
        assert!(!spool.join("exit").exists());

        let started = std::time::Instant::now();
        let done = call(
            &journal,
            "slow",
            &ctx,
            json!({ "command": "echo ran >> counter; echo never" }),
        )
        .await;
        assert_eq!(done.text, "first\nsecond\n(exit 4)");
        let value = done.value.as_deref().unwrap();
        assert_eq!(value["pid"], supervisor.id());
        assert_eq!(value["pgid"], supervisor.id());
        assert!(done.is_error);
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "did not wait"
        );
        assert_eq!(read(&ctx, "counter"), "ran\n", "it ran again");
        assert_eq!(supervisor.wait().unwrap().code(), Some(4));
    }

    #[tokio::test]
    async fn a_started_call_with_no_end_and_no_process_is_reported_cut_off() {
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        let spool = spool_of(&journal, "gone");
        std::fs::create_dir_all(&spool).unwrap();
        std::fs::write(spool.join("pid"), "999999\n").unwrap();
        std::fs::write(spool.join("stdout"), "partial\n").unwrap();

        let done = call(
            &journal,
            "gone",
            &ctx,
            json!({ "command": "echo ran >> counter" }),
        )
        .await;
        assert!(done.is_error);
        assert!(done.text.contains("may have partly run"), "{}", done.text);
        assert!(done.text.contains("stdout"), "{}", done.text);
        assert!(!ctx.cwd.join("counter").exists(), "it was run again");
    }

    #[tokio::test]
    async fn an_unsupervised_call_that_started_is_never_run_again() {
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        let args = json!({ "command": "echo ran >> counter; sleep 0", "detach": true });
        let first = call(&journal, "svc", &ctx, args.clone()).await;
        assert!(!first.is_error, "{}", first.text);
        eventually("the launch never ran", || ctx.cwd.join("counter").exists()).await;
        let again = call(&journal, "svc", &ctx, args).await;
        assert!(again.is_error);
        assert!(again.text.contains("may have partly run"), "{}", again.text);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(read(&ctx, "counter"), "ran\n");
    }

    #[tokio::test]
    async fn a_journal_without_a_call_id_or_job_key_uses_a_temporary_spool() {
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        // A journal alone does not give the command a durable spool.
        let out = crate::process::Journal::new(Some(&journal))
            .enter(run(&Bash::default(), &ctx, json!({ "command": "echo hi" })))
            .await;
        assert_eq!(out.text, "hi\n");
        assert!(!spool_of(&journal, "x").parent().unwrap().exists());
    }

    /// The real supervised path: the command ends while its pumps, stopped as
    /// on a machine too busy to run them, still hold what it last wrote. The
    /// call waits for them rather than calling them something left running.
    ///
    /// Process-wide state: run alone, in a fresh copy of the test binary that
    /// is a child subreaper. Stopped pumps whose shell exits are otherwise in
    /// an orphaned process group, and the kernel hangs them up (a pump that is
    /// merely slow is not).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_supervised_call_waits_for_its_pumps_still_copying() {
        if !alone_as_subreaper("a_supervised_call_waits_for_its_pumps_still_copying") {
            return;
        }
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        let spool = spool_of(&journal, "slow-pumps");
        let go = dir.path().join("go");
        let command = format!(
            "echo before; while [ ! -e '{}' ]; do sleep 0.05; done; echo after",
            go.display()
        );
        let (ctx2, journal2) = (
            ToolCtx {
                cwd: ctx.cwd.clone(),
            },
            journal.clone(),
        );
        // The pumps are still stopped when the deadline passes: a command
        // that ended in time is not stopped or reported timed out for them.
        let timeout = Duration::from_secs(15);
        let started = tokio::time::Instant::now();
        let task = tokio::spawn(async move {
            call(
                &journal2,
                "slow-pumps",
                &ctx2,
                json!({ "command": command, "timeout_ms": timeout.as_millis() as u64 }),
            )
            .await
        });
        eventually("the pumps never copied the first line", || {
            std::fs::read_to_string(spool.join("stdout")).is_ok_and(|out| out == "before\n")
                && crate::spool::pump_pids(&spool).len() == 2
        })
        .await;
        let pumps = crate::spool::pump_pids(&spool);
        for pump in &pumps {
            unsafe { libc::kill(*pump, libc::SIGSTOP) };
        }
        std::fs::write(&go, "").unwrap();
        eventually("the command never ended", || spool.join("exit").exists()).await;
        assert!(started.elapsed() < timeout, "the command ended too late to test");
        let cont = (tokio::time::Instant::now() + EXIT_DRAIN + Duration::from_secs(1))
            .max(started + timeout + Duration::from_secs(1));
        tokio::time::sleep_until(cont).await;
        for pump in &pumps {
            unsafe { libc::kill(*pump, libc::SIGCONT) };
        }
        let out = task.await.unwrap();
        assert_eq!(out.text, "before\nafter\n");
    }

    /// Runs the test `name` alone in a fresh copy of the test binary and
    /// returns false here; returns true in that copy, made a child subreaper.
    #[cfg(target_os = "linux")]
    fn alone_as_subreaper(name: &str) -> bool {
        const HELPER: &str = "BRUH_TEST_SUBREAPER";
        if std::env::var_os(HELPER).is_some() {
            // SAFETY: a plain prctl on this process.
            assert_eq!(
                unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
                0
            );
            return true;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("tools::bash::tests::{name}"),
                "--test-threads=1",
            ])
            .env(HELPER, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        false
    }

    /// A shell killed before it recorded its exit gets no copy wait: its tail
    /// waits for the group, which may never end, so the call keeps the 2 s
    /// exit drain rather than waiting a minute for nothing.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_shell_that_left_no_exit_gets_no_copy_wait() {
        if !alone_as_subreaper("a_shell_that_left_no_exit_gets_no_copy_wait") {
            return;
        }
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        let spool = spool_of(&journal, "no-exit");
        let go = dir.path().join("go");
        let gone = dir.path().join("gone");
        // The subshell kills its shell, then ends: no `exit` is written.
        let command = format!(
            "echo before; while [ ! -e '{}' ]; do sleep 0.05; done; echo after; kill -9 $$; touch '{}'",
            go.display(),
            gone.display()
        );
        let (ctx2, journal2) = (
            ToolCtx {
                cwd: ctx.cwd.clone(),
            },
            journal.clone(),
        );
        let task = tokio::spawn(async move {
            call(
                &journal2,
                "no-exit",
                &ctx2,
                json!({ "command": command, "timeout_ms": 300_000 }),
            )
            .await
        });
        eventually("the pumps never copied the first line", || {
            std::fs::read_to_string(spool.join("stdout")).is_ok_and(|out| out == "before\n")
                && crate::spool::pump_pids(&spool).len() == 2
        })
        .await;
        let pumps = crate::spool::pump_pids(&spool);
        for pump in &pumps {
            unsafe { libc::kill(*pump, libc::SIGSTOP) };
        }
        std::fs::write(&go, "").unwrap();
        eventually("the command never ended", || gone.exists()).await;
        let out = tokio::time::timeout(Duration::from_secs(20), task).await;
        for pump in &pumps {
            unsafe { libc::kill(*pump, libc::SIGCONT) };
        }
        let out = out.expect("waited for copying that cannot finish").unwrap();
        assert!(!spool.join("exit").exists());
        assert!(out.text.starts_with("before\n"), "{}", out.text);
    }

    /// Output that arrives after the shell has ended, as from a pump still copying.
    struct LateOutput {
        data: &'static [u8],
        sent: bool,
        /// What `still_copying` says: false as for output a leftover holds.
        copying: bool,
        sleep: std::pin::Pin<Box<tokio::time::Sleep>>,
    }

    impl LateOutput {
        fn after(delay: Duration, data: &'static [u8]) -> Self {
            let at = tokio::time::Instant::now() + delay;
            LateOutput {
                data,
                sent: false,
                copying: true,
                sleep: Box::pin(tokio::time::sleep_until(at)),
            }
        }

        /// Held by something the command left running, not bruh's copying.
        fn held_by_a_leftover(mut self) -> Self {
            self.copying = false;
            self
        }
    }

    impl AsyncRead for LateOutput {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.sleep.as_mut().poll(cx).is_pending() {
                return std::task::Poll::Pending;
            }
            if !self.sent {
                self.sent = true;
                buf.put_slice(self.data);
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl Reader for LateOutput {
        fn still_copying(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
            // As a real spool whose pumps hold the pipes only read-only, or
            // one a leftover holds for writing.
            let copying = self.copying;
            Some(Arc::new(move || copying))
        }
    }

    /// On a busy machine bruh's output pumps can still be copying what a
    /// command wrote when it ends. That is not something the command left
    /// running: the call waits for it and returns all of it. Before, the call
    /// gave up after EXIT_DRAIN, said something was left running and dropped
    /// the rest (output_is_capped, 1 in 24 at 6x oversubscription).
    #[tokio::test]
    async fn output_still_being_copied_when_the_command_ends_is_all_returned() {
        let mut cmd = tokio::process::Command::new("true");
        crate::process::isolate(&mut cmd);
        let child = cmd.spawn().unwrap();
        let group = crate::process::Group::adopt(child.id());
        let done = run_bounded(
            Waiter::Child(child),
            group,
            Some(LateOutput::after(
                EXIT_DRAIN + Duration::from_secs(1),
                b"copied late\n",
            )),
            Some(LateOutput::after(Duration::ZERO, b"")),
            Some(Duration::from_secs(60)),
            None,
            super::super::spill::MAX_SPILL_BYTES,
            None,
        )
        .await;
        assert!(done.text.contains("copied late"), "{}", done.text);
        assert!(!done.text.contains("left running"), "{}", done.text);
    }

    /// A deadline that passes in the exit drain, while only bruh's copying is
    /// left, does not stop a command that ended in time or call it timed out.
    #[tokio::test]
    async fn a_deadline_in_the_exit_drain_does_not_stop_a_command_whose_output_is_being_copied() {
        let mut cmd = tokio::process::Command::new("true");
        crate::process::isolate(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let group = crate::process::Group::adopt(child.id());
        // Ended before the call starts: the deadline falls in the exit drain.
        child.wait().await.unwrap();
        let done = run_bounded(
            Waiter::Child(child),
            group,
            Some(LateOutput::after(Duration::from_secs(1), b"copied late\n")),
            Some(LateOutput::after(Duration::ZERO, b"")),
            Some(Duration::from_millis(300)),
            None,
            super::super::spill::MAX_SPILL_BYTES,
            None,
        )
        .await;
        assert_eq!(done.text, "copied late\n");
    }

    /// The hold-off is only for bruh's copying: a deadline in the exit drain
    /// while something the command left running holds the output still stops
    /// the group and says the command timed out.
    #[tokio::test]
    async fn a_deadline_in_the_exit_drain_still_stops_what_holds_the_output() {
        let mut cmd = tokio::process::Command::new("true");
        crate::process::isolate(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let group = crate::process::Group::adopt(child.id());
        child.wait().await.unwrap();
        let done = run_bounded(
            Waiter::Child(child),
            group,
            Some(LateOutput::after(Duration::from_secs(1), b"written late\n").held_by_a_leftover()),
            Some(LateOutput::after(Duration::ZERO, b"").held_by_a_leftover()),
            Some(Duration::from_millis(300)),
            None,
            super::super::spill::MAX_SPILL_BYTES,
            None,
        )
        .await;
        assert!(
            done.text
                .contains("(timed out after 300ms and was stopped)"),
            "{}",
            done.text
        );
    }

    /// What tells bruh's pumps apart from what a command left running: a pump
    /// holds the pipe read-only, a leftover holds it for writing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pump_is_not_something_left_running_and_a_writer_is() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for name in ["out", "err"] {
            let status = std::process::Command::new("mkfifo")
                .arg(d.join(name))
                .status()
                .unwrap();
            assert!(status.success());
        }
        let pump = |name: &str, fifo: &str| {
            std::process::Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "exec cat <'{}' >'{}'",
                    d.join(fifo).display(),
                    d.join(name).display()
                ))
                .spawn()
                .unwrap()
        };
        let mut pumps = [pump("stdout", "out"), pump("stderr", "err")];
        let mut writer = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                // One process holds the write ends: the shell becomes the sleep.
                "exec 3>'{}' 4>'{}'; touch '{}'; exec sleep 30",
                d.join("out").display(),
                d.join("err").display(),
                d.join("ready").display()
            ))
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !(d.join("ready").exists() && crate::spool::pump_pids(d).len() == 2) {
            assert!(std::time::Instant::now() < deadline, "pumps never attached");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !crate::spool::nothing_left_running(d),
            "a writer still holds the pipes"
        );
        for pump in &pumps {
            unsafe { libc::kill(pump.id() as i32, libc::SIGSTOP) };
        }
        writer.kill().unwrap();
        writer.wait().unwrap();
        assert!(
            crate::spool::nothing_left_running(d),
            "only the (paused) pumps hold it"
        );
        for pump in &mut pumps {
            unsafe { libc::kill(pump.id() as i32, libc::SIGCONT) };
            pump.wait().unwrap();
        }
        assert!(crate::spool::nothing_left_running(d), "nothing holds it");
    }

    #[tokio::test]
    async fn stopping_a_supervised_call_still_kills_its_group() {
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        let spool = spool_of(&journal, "stop");
        let ctx2 = ToolCtx {
            cwd: ctx.cwd.clone(),
        };
        let journal2 = journal.clone();
        let task = tokio::spawn(async move {
            call(
                &journal2,
                "stop",
                &ctx2,
                json!({ "command": "sleep 100 & echo $! > child.pid; wait" }),
            )
            .await
        });
        eventually("the command never started", || {
            spool.join("pid").exists() && ctx.cwd.join("child.pid").exists()
        })
        .await;
        let pgid = pgid_of(&spool);
        let child: i32 = read(&ctx, "child.pid").trim().parse().unwrap();
        assert!(crate::process::group_exists(pgid));
        assert!(crate::process::Scope::root().groups().contains(&pgid));

        // Cancellation is dropping the call's future.
        task.abort();
        let _ = task.await;
        eventually("the group survived its call", || {
            !crate::process::group_exists(pgid)
        })
        .await;
        eventually("the child survived its call", || unsafe {
            libc::kill(child, 0) != 0
        })
        .await;
    }

    #[tokio::test]
    async fn terminating_a_scope_kills_a_supervised_group() {
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        let spool = spool_of(&journal, "scoped");
        let scope = crate::process::Scope::new();
        let (ctx2, journal2) = (
            ToolCtx {
                cwd: ctx.cwd.clone(),
            },
            journal.clone(),
        );
        let task = tokio::spawn(scope.clone().enter(async move {
            call(
                &journal2,
                "scoped",
                &ctx2,
                json!({ "command": "sleep 100" }),
            )
            .await
        }));
        eventually("the command never started", || spool.join("pid").exists()).await;
        let pgid = pgid_of(&spool);
        assert_eq!(scope.groups(), [pgid]);
        scope.terminate(Duration::from_secs(5)).await;
        let done = task.await.unwrap();
        assert!(done.is_error);
        eventually("the group survived", || !crate::process::group_exists(pgid)).await;
    }

    /// Without a journal, the command's temporary spool cannot be reattached,
    /// so a suspend stops it rather than leaving it orphaned. Process-wide
    /// state: run alone.
    #[tokio::test]
    async fn suspending_stops_a_command_with_a_temporary_spool() {
        const HELPER: &str = "BRUH_TEST_SUSPEND_TEMPORARY";
        if std::env::var_os(HELPER).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tools::bash::tests::suspending_stops_a_command_with_a_temporary_spool",
                    "--test-threads=1",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let (_dir, ctx) = fixture();
        let ctx2 = ToolCtx {
            cwd: ctx.cwd.clone(),
        };
        // No journal: the supervisor gets a temporary spool. `$$` is the
        // group's leader, as the supervisor's script keeps it.
        let task = tokio::spawn(async move {
            run(
                &Bash::default(),
                &ctx2,
                json!({ "command": "echo $$ > leader; sleep 100" }),
            )
            .await
        });
        eventually("the command never started", || {
            std::fs::read_to_string(ctx.cwd.join("leader")).is_ok_and(|s| s.ends_with('\n'))
        })
        .await;
        let pgid: i32 = read(&ctx, "leader").trim().parse().unwrap();
        assert!(crate::process::group_exists(pgid));

        crate::process::suspend_detached();
        crate::process::shutdown(Duration::from_millis(500)).await;
        crate::process::kill_all();
        task.abort();
        let _ = task.await;
        eventually("the suspend left an orphan running", || {
            !crate::process::group_exists(pgid)
        })
        .await;
    }

    /// Process-wide state: run alone, in a fresh copy of the test binary.
    #[tokio::test]
    async fn suspending_leaves_a_supervised_group_running() {
        const HELPER: &str = "BRUH_TEST_SUSPEND";
        if std::env::var_os(HELPER).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tools::bash::tests::suspending_leaves_a_supervised_group_running",
                    "--test-threads=1",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let (dir, ctx) = fixture();
        let journal = dir.path().join("session.jsonl");
        let spool = spool_of(&journal, "suspended");
        let (ctx2, journal2) = (
            ToolCtx {
                cwd: ctx.cwd.clone(),
            },
            journal.clone(),
        );
        let task = tokio::spawn(async move {
            call(
                &journal2,
                "suspended",
                &ctx2,
                json!({ "command": "echo started; sleep 2; echo finished" }),
            )
            .await
        });
        eventually("the command never started", || spool.join("pid").exists()).await;
        let pgid = pgid_of(&spool);

        crate::process::suspend_detached();
        crate::process::shutdown(Duration::from_millis(500)).await;
        crate::process::kill_all();
        task.abort();
        let _ = task.await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(crate::process::group_exists(pgid), "the suspend killed it");

        // It carries on to the end, and leaves its result for a later run
        // of the call (this process has closed its own scopes, so only a
        // fresh bruh can adopt it; reattaching is tested above).
        eventually("it never finished", || spool.join("exit").exists()).await;
        // The exit status is written as the command ends; its pump may still
        // be copying the last line into the file (seen 2 in 24 at 6x load).
        eventually("its output never landed", || {
            std::fs::read_to_string(spool.join("stdout"))
                .is_ok_and(|out| out == "started\nfinished\n")
        })
        .await;
    }
}
