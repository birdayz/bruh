//! Launching Firefox, learning where its BiDi socket is, and making sure it
//! does not outlive us.

use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::oneshot;

/// Firefox has to start, open a window and bind a socket. On a cold page cache
/// with a fresh profile that is slow; past this it is not coming up.
const LAUNCH: Duration = Duration::from_secs(45);

/// Kept for the error message when it does not come up. The interesting line
/// is always near the end.
const STDERR_KEEP: usize = 25;

/// How long to wait for something that has already happened: an exit status
/// after the process closed its output, or a reader task after end of stream.
const REAP: Duration = Duration::from_secs(2);

/// The file that records which Firefox is ours, so a crashed bruh does not
/// leave one holding the profile lock forever. RFC 0003 asks for it by name.
const PIDFILE: &str = "bruh.pid";

/// Lets BiDi script Firefox's chrome context (Firefox 159 and later).
pub(crate) const SYSTEM_ACCESS_ENV: &str = "MOZ_REMOTE_ALLOW_SYSTEM_ACCESS";

pub struct Config {
    pub binary: PathBuf,
    pub profile: PathBuf,
    /// An explicit empty per-launch profile: do not inspect the configured base
    /// or any linked source, and do not import saved/session cookies.
    pub fresh_profile: bool,
    /// Keep one profile across launches instead of a throwaway clone. Cookies,
    /// site data and history accumulate, as they do in a browser a person
    /// uses: Cloudflare and friends trust a visitor with a history. Seeded
    /// from the configured base on first use, then never copied or removed.
    pub persistent: bool,
    pub headless: bool,
    pub viewport: (u32, u32),
    /// A browser a frontend can show (RFC 0026): pages keep no back-forward
    /// cache, whose restored pages the recorder cannot hear.
    pub watchable: bool,
    /// BiDi may script Firefox's chrome context, which native live-view
    /// streaming needs. Only for a watchable browser whose frontend streams
    /// (`bruh web`): the BiDi socket is on loopback, and chrome scripting is
    /// everything the user can do. The terminal watches frames and keeps it off.
    pub system_access: bool,
}

pub struct Launched {
    /// `ws://127.0.0.1:<port>/session`
    pub ws: String,
    pub session_cookies: Vec<serde_json::Value>,
    pub proc: Proc,
    /// Something the caller should pass on once, if anything.
    pub note: Option<String>,
    /// The remote agent was started at runtime as "not browser automation",
    /// so nothing page-visible needs to be injected or masked.
    pub native_agent: bool,
}

/// Whether this Firefox install carries bruh's runtime autoconfig: a copy of
/// Firefox with `defaults/pref/autoconfig.js` and `firefox.cfg` that starts
/// the remote agent only for launches bruh marks with `BRUH_DYNAMIC_AGENT`.
/// Any other Firefox, including the system one, is left on the command-line
/// path.
pub fn native_agent_available(binary: &Path) -> bool {
    ["defaults/pref/autoconfig.js", "firefox.cfg"]
        .iter()
        .all(|file| binary.parent().is_some_and(|dir| dir.join(file).is_file()))
}

/// Firefox's exit code when its remote agent cannot start
/// (`EXIT_CODE_NOT_AVAILABLE` in `RemoteAgent.sys.mjs`).
const AGENT_UNAVAILABLE: i32 = 69;

/// What an exit status means when Firefox gave up on its remote agent.
///
/// The usual reason is a port already in use. For a stealth Firefox that is
/// almost always a copy whose `omni.ja` lacks the `BRUH_AGENT_PORT` patch:
/// its runtime-started agent binds the fixed default port 9222, so the first
/// launch works and every concurrent one dies with this bare exit code.
fn agent_unavailable_hint(native_agent: bool, code: Option<i32>) -> &'static str {
    match (code, native_agent) {
        (Some(AGENT_UNAVAILABLE), true) => {
            " — its remote agent could not start, usually because its port is taken; a stealth Firefox whose omni.ja lacks the BRUH_AGENT_PORT patch always binds 9222, so rebuild it with crates/browser/stealth/make-stealth-firefox.sh"
        }
        (Some(AGENT_UNAVAILABLE), false) => {
            " — its remote agent could not start, usually because its port is taken"
        }
        _ => "",
    }
}

#[cfg(test)]
struct RemoveTrace {
    group_alive: bool,
    thread_id: std::thread::ThreadId,
}

/// Owns the browser's process group, and kills it on the way out.
///
/// Cancellation in this codebase is *drop*: Escape drops the turn's future
/// and nothing after the last await ever runs. So cleanup lives here, where it
/// runs whether the tool finished, failed, or was abandoned. Firefox forks
/// content processes, which is why this signals the group and not the pid.
pub struct Proc {
    pid: u32,
    child: Option<tokio::process::Child>,
    profile: Option<HeldProfile>,
    #[cfg(test)]
    on_remove: Option<Box<dyn FnOnce(RemoveTrace) + Send>>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        kill_group(self.pid);
        // Reap it and remove its profile clone off the async executor so a
        // large profile or dying content process does not stall the worker or
        // race removal with ENOTEMPTY. Drop cannot await, so hand cleanup to the
        // runtime when there is one.
        let child = self.child.take();
        let profile = self.profile.take();
        #[cfg(test)]
        let on_remove = self.on_remove.take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let pid = self.pid;
            handle.spawn(async move {
                if let Some(mut child) = child {
                    let _ = child.wait().await;
                }
                wait_group_exit(pid).await;
                if let Some(profile) = profile {
                    let _ = tokio::task::spawn_blocking(move || {
                        #[cfg(test)]
                        let trace = RemoveTrace {
                            group_alive: group_alive(pid),
                            thread_id: std::thread::current().id(),
                        };
                        drop(profile);
                        #[cfg(test)]
                        if let Some(hook) = on_remove {
                            hook(trace);
                        }
                    })
                    .await;
                }
            });
        } else {
            wait_group_exit_sync(self.pid);
            #[cfg(test)]
            let trace = RemoveTrace {
                group_alive: group_alive(self.pid),
                thread_id: std::thread::current().id(),
            };
            drop(profile);
            #[cfg(test)]
            if let Some(hook) = on_remove {
                hook(trace);
            }
        }
    }
}

#[cfg(unix)]
fn group_alive(pid: u32) -> bool {
    i32::try_from(pid).is_ok_and(bruh_core::process::group_exists)
}

async fn wait_group_exit(pid: u32) {
    #[cfg(unix)]
    for _ in 0..50 {
        if !group_alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    #[cfg(not(unix))]
    let _ = pid;
}

fn wait_group_exit_sync(pid: u32) {
    #[cfg(unix)]
    for _ in 0..20 {
        if !group_alive(pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Signal a whole process group.
///
/// The negative-pid form is a loaded gun: `kill(0, ..)` signals *our own*
/// group — bruh killing itself — and `kill(-1, ..)` signals everything this
/// user can signal. Neither is a plausible child, so refusing them costs
/// nothing against a failure mode that is total.
#[cfg(unix)]
fn kill_group(pid: u32) {
    let Ok(pid) = i32::try_from(pid) else { return };
    if pid <= 1 {
        return;
    }
    unsafe { libc::kill(-pid, libc::SIGKILL) };
}

#[cfg(not(unix))]
fn kill_group(_pid: u32) {}

/// The profile a launch runs with: a throwaway clone that is removed on
/// close, or the persistent profile that stays for the next session. Both are
/// behind a lock so one browser at a time uses either.
pub(crate) enum HeldProfile {
    Temp(tempfile::TempDir),
    Persistent {
        path: PathBuf,
        _lock: std::fs::File,
    },
}

impl HeldProfile {
    pub(crate) fn path(&self) -> &Path {
        match self {
            HeldProfile::Temp(temp) => temp.path(),
            HeldProfile::Persistent { path, .. } => path,
        }
    }
}

/// Where the persistent profile lives, beside the configured base.
pub(crate) fn persistent_dir(base: &Path) -> PathBuf {
    base.parent()
        .unwrap_or_else(|| Path::new("."))
        .join("persistent-session")
}

/// The persistent profile, seeded once from the configured base and then left
/// alone. The first caller to create it wins; later calls just lock it.
async fn persistent_profile(base: &Path) -> Result<(HeldProfile, Option<String>)> {
    let dir = persistent_dir(base);
    if !dir.exists() {
        let base = base.to_path_buf();
        let (clone, _source) =
            tokio::task::spawn_blocking(move || crate::snapshot::clone_with_source(&base))
                .await??;
        // Adopt the clone as the persistent profile. Forget the TempDir so its
        // drop never removes the directory it handed over.
        std::fs::rename(clone.path(), &dir)
            .with_context(|| format!("adopting {} as the persistent profile", dir.display()))?;
        std::mem::forget(clone);
    }
    let lock = crate::snapshot::lock(&dir, true)?;
    Ok((
        HeldProfile::Persistent {
            path: dir.clone(),
            _lock: lock,
        },
        Some(format!(
            "browser uses the persistent profile {} — cookies, site data and history are kept between sessions",
            dir.display()
        )),
    ))
}

pub async fn launch(cfg: &Config) -> Result<Launched> {
    let (profile, session_cookies, note) = if cfg.persistent {
        let (profile, note) = persistent_profile(&cfg.profile).await?;
        (profile, Vec::new(), note)
    } else if cfg.fresh_profile {
        let mut builder = tempfile::Builder::new();
        builder.prefix("bruh-firefox-fresh-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let profile = builder
            .tempdir()
            .context("creating an empty browser profile")?;
        (
            HeldProfile::Temp(profile),
            Vec::new(),
            Some("browser uses an empty temporary profile — no saved cookies or logins imported; removed on close".into()),
        )
    } else {
        let base = cfg.profile.clone();
        let (profile, source) =
            tokio::task::spawn_blocking(move || crate::snapshot::clone_with_source(&base))
                .await??;
        let session_cookies = crate::session_cookies::load(profile.path())?;
        let note = Some(match source {
            Some(source) => format!(
                "browser uses a fresh private snapshot of selected Firefox profile {} — changes are discarded on close, never written back",
                source.display()
            ),
            None => format!(
                "browser uses a private copy of {} — changes are discarded on close",
                cfg.profile.display()
            ),
        });
        (HeldProfile::Temp(profile), session_cookies, note)
    };
    write_prefs(profile.path(), cfg.headless, cfg.watchable)?;

    let mut cmd = tokio::process::Command::new(&cfg.binary);
    cmd.arg("--profile")
        .arg(profile.path())
        // Never talk to the Firefox the user is already running, and never let
        // this window join it: a remote instance would ignore our profile and
        // our port, and the model would be driving their browser.
        .arg("--no-remote")
        .arg("--new-instance");
    // Firefox 159 reads system access from the environment only, and its
    // initial tab is refused to BiDi as privileged when launched with the old
    // `--remote-allow-system-access` flag. A browser nobody can watch never
    // inherits the variable from ours.
    if cfg.system_access {
        cmd.env(SYSTEM_ACCESS_ENV, "1");
    } else {
        cmd.env_remove(SYSTEM_ACCESS_ENV);
    }
    // A Firefox with bruh's autoconfig starts its remote agent at runtime as
    // "not browser automation": navigator.webdriver stays natively false and
    // no page-visible script is injected. The config engages only for a
    // launch marked in the environment, and the port is allocated atomically,
    // as the command-line form is.
    let native_agent = native_agent_available(&cfg.binary);
    if native_agent {
        cmd.env("BRUH_DYNAMIC_AGENT", "1")
            .env("BRUH_AGENT_PORT", "0");
    } else {
        // 0 means "pick one and say which", which is the only way two bruh
        // sessions can run at once.
        cmd.arg("--remote-debugging-port").arg("0");
    }
    if cfg.headless {
        let (vw, vh) = cfg.viewport;
        // Give headless a realistic desktop monitor larger than the window
        // (including runtime set_viewport sizes up to 1920x1080 + chrome).
        cmd.env("MOZ_HEADLESS_WIDTH", (vw + 256).max(2560).to_string());
        cmd.env("MOZ_HEADLESS_HEIGHT", (vh + 256).max(1440).to_string());
        cmd.arg("--headless");
    }
    cmd.arg("--width")
        .arg(cfg.viewport.0.to_string())
        .arg("--height")
        .arg((cfg.viewport.1 + 86).to_string());
    cmd.arg("about:blank");

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        // Its own group, so one signal reaches the content processes too.
        .process_group(0);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("starting {}", cfg.binary.display()))?;
    let pid = child.id().unwrap_or(0);
    let _ = std::fs::write(profile.path().join(PIDFILE), pid.to_string());

    // Read stderr forever, not just until the URL appears. Firefox writes to it
    // for the whole run, and a pipe nobody drains fills up and blocks the
    // browser mid-navigation.
    let stderr = child.stderr.take().expect("stderr was piped");
    let (url_tx, url_rx) = oneshot::channel::<String>();
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let reading = tokio::spawn(drain_stderr(stderr, url_tx, tail.clone()));

    // Armed before the wait, not after it. A launch that times out still has a
    // Firefox to kill, and dropping a `Child` on its own only detaches it.
    let mut proc = Proc {
        pid,
        child: Some(child),
        profile: Some(profile),
        #[cfg(test)]
        on_remove: None,
    };
    let child = proc.child.as_mut().expect("just spawned");

    // Settled first, reported second. The reason a launch failed is in what the
    // process printed, and on the paths where it *has* exited that output may
    // still be in flight — so those wait for the reader before saying anything.
    enum Outcome {
        Announced(String),
        Gone(String),
        Silent,
    }

    let outcome = tokio::select! {
        url = url_rx => match url {
            Ok(url) => Outcome::Announced(url),
            Err(_) => Outcome::Gone("closed its output without announcing a BiDi port".into()),
        },
        _ = child.wait() => Outcome::Gone("stopped".into()),
        _ = tokio::time::sleep(LAUNCH) => Outcome::Silent,
    };

    let ws = match outcome {
        Outcome::Announced(url) => url,
        // The diagnostic must not be dropped in a race with the process exit.
        Outcome::Gone(reason) => {
            let printed = drained(reading, &tail).await;
            // A dying process closes its stderr and exits at the same moment,
            // so both branches above are true and either could win the race.
            // The exit status is the better first line, and asking for it here
            // rather than in the branch makes the message the same either way:
            // a diagnostic that depends on which future polled first is a
            // diagnostic nobody can act on.
            let how = match tokio::time::timeout(REAP, child.wait()).await {
                Ok(Ok(status)) => format!(
                    "exited with {status}{}",
                    agent_unavailable_hint(native_agent, status.code())
                ),
                Ok(Err(e)) => format!("could not be waited on: {e}"),
                Err(_) => reason,
            };
            bail!("firefox {how}{printed}")
        }
        // Still running, so its stderr is still open and there is nothing to
        // wait for. Whatever it has said so far is all there is.
        Outcome::Silent => bail!(
            "firefox did not announce a BiDi port within {}s{}",
            LAUNCH.as_secs(),
            tail_of(&tail)
        ),
    };

    Ok(Launched {
        ws,
        proc,
        note,
        session_cookies,
        native_agent,
    })
}

async fn drain_stderr<R: AsyncRead + Unpin>(
    stderr: R,
    url_tx: oneshot::Sender<String>,
    keep: Arc<Mutex<VecDeque<String>>>,
) {
    let mut reader = BufReader::new(stderr);
    let mut url_tx = Some(url_tx);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if buf.ends_with(b"\n") {
                    buf.pop();
                    if buf.ends_with(b"\r") {
                        buf.pop();
                    }
                }
                let line = String::from_utf8_lossy(&buf).into_owned();
                if let Some(url) = bidi_url(&line)
                    && let Some(tx) = url_tx.take()
                {
                    let _ = tx.send(url);
                }
                let mut keep = keep.lock().unwrap();
                keep.push_back(line);
                while keep.len() > STDERR_KEEP {
                    keep.pop_front();
                }
            }
        }
    }
}

/// `WebDriver BiDi listening on ws://127.0.0.1:34567` — the line Firefox prints
/// when the remote agent is up. The port is not knowable any other way when it
/// was asked to choose one.
fn bidi_url(line: &str) -> Option<String> {
    if !line.contains("WebDriver BiDi listening") {
        return None;
    }
    let at = line.find("ws://")?;
    let url = line[at..].trim().to_string();
    // Firefox announces the endpoint root; commands go to the session path.
    Some(match url.strip_suffix('/') {
        Some(trimmed) => format!("{trimmed}/session"),
        None if url.ends_with("/session") => url,
        None => format!("{url}/session"),
    })
}

/// Everything the process printed, once the reader has finished with it.
///
/// A child that has exited closes its stderr, so the reading task ends on its
/// own; the timeout is only there so a stuck pipe cannot turn a failed launch
/// into a hang.
async fn drained(
    reading: tokio::task::JoinHandle<()>,
    tail: &Arc<Mutex<VecDeque<String>>>,
) -> String {
    let _ = tokio::time::timeout(REAP, reading).await;
    tail_of(tail)
}

fn tail_of(tail: &Arc<Mutex<VecDeque<String>>>) -> String {
    let lines = tail.lock().unwrap();
    if lines.is_empty() {
        return String::new();
    }
    format!("\n{}", lines.iter().cloned().collect::<Vec<_>>().join("\n"))
}

/// Whether a running Firefox holds this profile.
///
/// Firefox writes a `lock` symlink whose target ends in the pid holding it, and
/// leaves it behind on a crash — so the symlink existing is not the question,
/// the pid being alive is. Getting that backwards refuses to start forever after
/// one crash, which is a bug shipped more than once elsewhere.
pub(crate) fn held_by_a_live_browser(profile: &Path) -> bool {
    let Ok(target) = std::fs::read_link(profile.join("lock")) else {
        return !matches!(std::fs::symlink_metadata(profile.join("lock")), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    };
    // `<addr>:+<pid>`, and the `+` is conditional — Firefox writes it only when
    // it also took the fcntl lock, so the pid is read from after the last colon
    // with the `+` optional.
    let target = target.to_string_lossy();
    let Some(tail) = target.rsplit(':').next() else {
        return false;
    };
    match tail.trim_start_matches('+').parse::<u32>() {
        // An unparseable target means a shape we do not understand, and
        // treating that as "free" is how two browsers end up on one profile.
        Err(_) => true,
        Ok(pid) => is_alive(pid),
    }
}

#[cfg(unix)]
fn is_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    // Signal 0 checks for existence without delivering anything.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(not(unix))]
fn is_alive(_pid: u32) -> bool {
    true
}

/// Called only for a clone whose owning bruh process is dead. Uncertain live
/// processes are retained, never signalled or deprived of their profile.
pub(crate) fn reap_abandoned(profile: &Path) -> bool {
    let path = profile.join(PIDFILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let Ok(pid) = text.trim().parse::<u32>() else {
                return false;
            };
            if crate::profiles::process_alive(pid) {
                if !is_ours(pid, profile) {
                    return false;
                }
                kill_group(pid);
                return true;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    !held_by_a_live_browser(profile)
}

#[cfg(target_os = "linux")]
fn is_ours(pid: u32, profile: &Path) -> bool {
    let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    // Arguments are NUL-separated; the profile path is one of them verbatim.
    use std::os::unix::ffi::OsStrExt;
    let args: Vec<_> = cmdline.split(|b| *b == 0).collect();
    args.iter().take(2).any(|arg| {
        Path::new(std::ffi::OsStr::from_bytes(arg))
            .file_name()
            .is_some_and(|name| name.to_string_lossy().contains("firefox"))
    }) && args
        .windows(2)
        .any(|pair| pair[0] == b"--profile" && pair[1] == profile.as_os_str().as_bytes())
}

/// Without `/proc` there is no way to confirm the pid is still the process we
/// recorded, and killing on a guess is worse than leaking one browser.
#[cfg(not(target_os = "linux"))]
fn is_ours(_pid: u32, _profile: &Path) -> bool {
    false
}

/// Firefox's remote agent otherwise installs its whole WebDriver "recommended
/// preferences" set as defaults, and pages can observe several of them: popups
/// open without a click, geolocation and permissions use test providers,
/// tracking protection is off, screen orientation locks. The set is switched
/// off, and only these entries are kept. None of them is visible to a page;
/// they keep first-run pages, prompts and background work from getting in the
/// way of a session.
const AUTOMATION_PREFS: &str = r#"
// Firefox's WebDriver recommended preferences are off; these are the ones kept.
user_pref("remote.prefs.recommended", false);
// No first-run, what's-new or terms pages, and no restore after a crash.
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("startup.homepage_welcome_url", "about:blank");
user_pref("startup.homepage_welcome_url.additional", "");
user_pref("browser.preonboarding.enabled", false);
user_pref("termsofuse.bypassNotification", true);
user_pref("browser.contentblocking.introCount", 99);
user_pref("datareporting.policy.dataSubmissionPolicyBypassNotification", true);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("toolkit.startup.max_resumed_crashes", -1);
// No prompt that waits for a human.
user_pref("browser.tabs.warnOnClose", false);
user_pref("browser.tabs.warnOnCloseOtherTabs", false);
user_pref("browser.tabs.warnOnOpen", false);
user_pref("browser.warnOnQuit", false);
user_pref("dom.max_script_run_time", 0);
user_pref("dom.max_chrome_script_run_time", 0);
user_pref("dom.ipc.reportProcessHangs", false);
user_pref("dom.successive_dialog_time_limit", 0);
user_pref("network.http.prompt-temp-redirect", false);
user_pref("security.notification_enable_delay", 0);
user_pref("browser.download.panel.shown", true);
user_pref("browser.download.alwaysOpenPanel", false);
// Input is delivered as soon as it is sent, a long scroll is not cut to one
// page, and a file input takes a path.
user_pref("dom.input_events.security.minNumTicks", 0);
user_pref("dom.input_events.security.minTimeElapsedInMS", 0);
user_pref("mousewheel.allow_scrolling_more_than_one_page", true);
user_pref("dom.file.createInChild", true);
// A tab being driven is never unloaded or deprioritized.
user_pref("browser.tabs.unloadOnLowMemory", false);
user_pref("dom.ipc.processPriorityManager.enabled", false);
user_pref("threads.lower_mainthread_priority_in_background.enabled", false);
// The private copy saves and fills nothing, offers no translations, updates
// nothing and reports nothing.
user_pref("signon.rememberSignons", false);
user_pref("signon.autofillForms", false);
user_pref("extensions.formautofill.addresses.enabled", false);
user_pref("extensions.formautofill.creditCards.enabled", false);
user_pref("browser.translations.enable", false);
user_pref("app.update.disabledForTesting", true);
user_pref("app.normandy.api_url", "");
user_pref("browser.backup.enabled", false);
user_pref("browser.ml.enable", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("datareporting.healthreport.uploadEnabled", false);
user_pref("datareporting.usage.uploadEnabled", false);
// The copy carries the profile's Firefox account; Sync must not upload this
// session's history from it.
user_pref("identity.fxaccounts.auth.uri", "https://{server}/dummy/fxa");
// A local file, such as a widget preview, may load the files beside it.
user_pref("security.fileuri.strict_origin_policy", false);
// A Firefox with bruh's autoconfig starts the remote agent at runtime as
// "not browser automation"; these prefs permit it and keep it quiet. They
// change nothing for a Firefox without the autoconfig.
user_pref("remote.experimental.dynamicstart.enabled", true);
user_pref("remote.experimental.dynamicstart.prompt.enabled", false);
user_pref("remote.experimental.dynamicstart.banner.enabled", false);
user_pref("remote.experimental.dynamicstart.connectionbanner.enabled", false);
// An error response with an empty body shows as that empty page.
user_pref("browser.http.blank_page_with_error_response.enabled", true);
"#;

/// Prepare only the private launch clone: preserve customization, but permit
/// native page focus and keep headful rendering independent of workspace visibility.
/// A browser a human can watch keeps no pages in the back-forward cache: a
/// page restored from it announces no load and its recorder falls silent.
fn write_prefs(profile: &Path, headless: bool, watchable: bool) -> Result<()> {
    let path = profile.join("user.js");
    let defaults = r#"// Startup defaults supplied by bruh.
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("browser.aboutwelcome.enabled", false);
user_pref("browser.messaging-system.whatsNewPanel.enabled", false);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("browser.tabs.warnOnClose", false);
user_pref("app.update.auto", false);
user_pref("app.update.checkInstallTime", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("datareporting.healthreport.uploadEnabled", false);
user_pref("toolkit.telemetry.enabled", false);
user_pref("browser.discovery.enabled", false);
user_pref("extensions.getAddons.showPane", false);
user_pref("extensions.update.enabled", false);
user_pref("services.sync.engine.addons", false);
user_pref("network.protocol-handler.external-default", false);
"#;
    let mut prefs = match std::fs::read_to_string(&path) {
        Ok(prefs) => prefs,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => defaults.to_string(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    const FOCUS: &str = "\n// Required for native page focus in this private automation clone.\nuser_pref(\"dom.disable_window_flip\", false);\n";
    let mut required = format!("{AUTOMATION_PREFS}{FOCUS}");
    if headless {
        // Headless Firefox has no physical pointing device and defaults both to 0,
        // making (hover:hover) and (pointer:fine) false; 6 = Fine (2) | Hover (4).
        required.push_str("\n// Desktop mouse pointer capabilities in headless mode.\nuser_pref(\"ui.primaryPointerCapabilities\", 6);\nuser_pref(\"ui.allPointerCapabilities\", 6);\n");
    }
    // A hidden workspace's compositor never focuses a window, and a headless
    // window has no window manager at all. BiDi activation then waits for
    // focus that never comes, and a page that asks document.hasFocus() would
    // see a browser nobody is watching. The window is as focused as it is for
    // the human looking at it.
    required.push_str("\n// Treat the window as focused even when no compositor ever focuses it.\nuser_pref(\"focusmanager.testmode\", true);\n");

    if cfg!(target_os = "linux") && !headless {
        // Wayland stops frame callbacks for hidden windows. Firefox can then
        // stop rAF and ResizeObserver even while BiDi keeps serving screenshots.
        required.push_str("\n// Keep rendering on a hidden workspace without raising the window.\nuser_pref(\"widget.wayland.vsync.enabled\", false);\n");
    }
    if watchable {
        required.push_str("\n// Back and forward load pages afresh, so the live viewer hears them.\nuser_pref(\"browser.sessionhistory.max_total_viewers\", 0);\n");
    }
    if !prefs.ends_with(&required) {
        prefs.push_str(&required);
        std::fs::write(&path, prefs).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_announced_endpoint_becomes_a_session_url() {
        assert_eq!(
            bidi_url("1761... WebDriver BiDi listening on ws://127.0.0.1:34567").as_deref(),
            Some("ws://127.0.0.1:34567/session")
        );
        // Whatever shape the line takes, the path is not doubled.
        assert_eq!(
            bidi_url("WebDriver BiDi listening on ws://127.0.0.1:1/").as_deref(),
            Some("ws://127.0.0.1:1/session")
        );
        assert_eq!(
            bidi_url("WebDriver BiDi listening on ws://127.0.0.1:1/session").as_deref(),
            Some("ws://127.0.0.1:1/session")
        );
    }

    /// The CDP line looks similar and is not it.
    #[test]
    fn other_output_is_not_mistaken_for_the_endpoint() {
        assert!(bidi_url("DevTools listening on ws://127.0.0.1:9222/devtools/browser/x").is_none());
        assert!(bidi_url("console.error: something").is_none());
    }

    #[test]
    fn prefs_preserve_customization_but_require_page_focus() {
        let dir = tempfile::tempdir().unwrap();
        write_prefs(dir.path(), true, false).unwrap();
        let written = std::fs::read_to_string(dir.path().join("user.js")).unwrap();
        assert!(written.contains("aboutwelcome"));
        assert!(written.contains("network.protocol-handler.external-default"));
        assert!(written.contains("services.sync.engine.addons"));

        let custom = "// mine\nuser_pref(\"dom.disable_window_flip\", true);";
        std::fs::write(dir.path().join("user.js"), custom).unwrap();
        write_prefs(dir.path(), true, false).unwrap();
        let prepared = std::fs::read_to_string(dir.path().join("user.js")).unwrap();
        assert!(prepared.starts_with(custom));
        assert!(prepared.contains("user_pref(\"dom.disable_window_flip\", false);\n"));
        assert!(prepared.contains("user_pref(\"ui.primaryPointerCapabilities\", 6);\n"));
        assert!(prepared.contains("user_pref(\"ui.allPointerCapabilities\", 6);\n"));
        assert!(!prepared.contains("aboutwelcome"));
        assert!(!prepared.contains("max_total_viewers"));
        write_prefs(dir.path(), true, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("user.js")).unwrap(),
            prepared
        );
    }

    /// The persistent profile lives beside the configured base, never inside
    /// the throwaway session directory namespace.
    #[test]
    fn the_persistent_profile_sits_beside_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("default");
        assert_eq!(
            persistent_dir(&base),
            dir.path().join("persistent-session")
        );
    }

    /// The runtime autoconfig is detected next to the binary, nowhere else.
    #[test]
    fn an_agent_that_cannot_start_names_the_unpatched_stealth_copy() {
        let stealth = agent_unavailable_hint(true, Some(69));
        assert!(stealth.contains("BRUH_AGENT_PORT"), "{stealth}");
        assert!(stealth.contains("make-stealth-firefox.sh"), "{stealth}");
        let stock = agent_unavailable_hint(false, Some(69));
        assert!(
            stock.contains("port is taken") && !stock.contains("omni.ja"),
            "{stock}"
        );
        assert_eq!(agent_unavailable_hint(true, Some(1)), "");
        assert_eq!(agent_unavailable_hint(true, None), "");
    }

    #[test]
    fn the_native_agent_requires_the_autoconfig_files_beside_the_binary() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("firefox");
        assert!(!native_agent_available(&binary));
        std::fs::create_dir_all(dir.path().join("defaults/pref")).unwrap();
        std::fs::write(dir.path().join("firefox.cfg"), "x").unwrap();
        assert!(!native_agent_available(&binary), "both files are required");
        std::fs::write(dir.path().join("defaults/pref/autoconfig.js"), "x").unwrap();
        assert!(native_agent_available(&binary));
    }

    /// Firefox's WebDriver defaults change what a page can observe, so they
    /// stay off, and none of the observable ones is set by hand either.
    #[test]
    fn webdriver_recommended_preferences_stay_off() {
        let dir = tempfile::tempdir().unwrap();
        write_prefs(dir.path(), true, false).unwrap();
        let prefs = std::fs::read_to_string(dir.path().join("user.js")).unwrap();
        assert!(prefs.contains("user_pref(\"remote.prefs.recommended\", false);\n"));
        // The clone keeps focusmanager.testmode on purpose: no compositor ever
        // focuses a hidden or headless window, and BiDi activation would wait
        // for that focus forever.
        assert!(
            prefs.contains("focusmanager.testmode"),
            "kept for window focus"
        );
        for observable in [
            "dom.disable_open_during_load",
            "dom.permissions.testing.enabled",
            "geo.provider",
            "privacy.trackingprotection",
            "dom.screenorientation.allow-lock",
            "dom.navigation.navigationRateLimit",
        ] {
            assert!(!prefs.contains(observable), "{observable} is set");
        }
    }

    #[test]
    fn a_watchable_browser_keeps_no_back_forward_cache() {
        let dir = tempfile::tempdir().unwrap();
        write_prefs(dir.path(), true, true).unwrap();
        let prepared = std::fs::read_to_string(dir.path().join("user.js")).unwrap();
        assert!(
            prepared.ends_with("user_pref(\"browser.sessionhistory.max_total_viewers\", 0);\n"),
            "{prepared}"
        );
        write_prefs(dir.path(), true, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("user.js")).unwrap(),
            prepared
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn headful_prefs_keep_rendering_without_changing_headless_customization() {
        for headless in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("user.js");
            let custom = "// mine\nuser_pref(\"widget.wayland.vsync.enabled\", true);\n";
            std::fs::write(&path, custom).unwrap();
            write_prefs(dir.path(), headless, false).unwrap();
            let prepared = std::fs::read_to_string(&path).unwrap();
            assert!(prepared.starts_with(custom));
            assert_eq!(
                prepared.contains("user_pref(\"widget.wayland.vsync.enabled\", false);"),
                !headless
            );
            assert_eq!(
                prepared.contains("user_pref(\"ui.primaryPointerCapabilities\", 6);"),
                headless
            );
            assert_eq!(
                prepared.contains("user_pref(\"ui.allPointerCapabilities\", 6);"),
                headless
            );
            assert!(prepared.contains("user_pref(\"dom.disable_window_flip\", false);"));
            assert!(!prepared.contains("aboutwelcome"));
            write_prefs(dir.path(), headless, false).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), prepared);
        }
    }

    /// A recorded pid that is not a Firefox on our profile is never signalled.
    /// The test uses pid 1, whose cmdline exists and is definitely not ours.
    #[test]
    fn a_foreign_pid_is_not_claimed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_ours(1, dir.path()));
        // Our own pid: a real process, right cmdline shape, wrong profile.
        assert!(!is_ours(std::process::id(), dir.path()));
    }

    #[test]
    fn a_live_lock_means_the_profile_is_taken_and_a_stale_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();

        // No lock at all.
        assert!(!held_by_a_live_browser(profile));

        // A lock held by this very process, which is certainly alive.
        let live = format!("127.0.0.1:+{}", std::process::id());
        std::os::unix::fs::symlink(&live, profile.join("lock")).unwrap();
        assert!(held_by_a_live_browser(profile));

        // The same shape without the conditional `+`, which Firefox omits on
        // filesystems where it cannot take the fcntl lock.
        std::fs::remove_file(profile.join("lock")).unwrap();
        std::os::unix::fs::symlink(
            format!("127.0.0.1:{}", std::process::id()),
            profile.join("lock"),
        )
        .unwrap();
        assert!(held_by_a_live_browser(profile));

        // A crash leaves the symlink behind. Refusing forever after one crash
        // is worse than the race it would prevent.
        std::fs::remove_file(profile.join("lock")).unwrap();
        std::os::unix::fs::symlink("127.0.0.1:+2147483646", profile.join("lock")).unwrap();
        assert!(!held_by_a_live_browser(profile));
    }

    /// A target in a shape this does not understand is treated as held: two
    /// browsers on one profile is the failure worth avoiding.
    #[test]
    fn an_unreadable_lock_is_assumed_to_be_held() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("something-else-entirely", dir.path().join("lock")).unwrap();
        assert!(held_by_a_live_browser(dir.path()));
    }

    #[test]
    fn an_unreadable_pidfile_is_retained_rather_than_guessed_at() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(PIDFILE), "not-a-pid").unwrap();
        assert!(!reap_abandoned(dir.path()));
    }

    #[tokio::test]
    async fn stderr_drain_survives_non_utf8_lines_before_and_after_bidi_url() {
        let (mut writer, reader) = tokio::io::duplex(4096);
        let (url_tx, url_rx) = oneshot::channel();
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let task = tokio::spawn(drain_stderr(reader, url_tx, tail.clone()));

        use tokio::io::AsyncWriteExt;
        writer
            .write_all(b"GTK warning: bad path \xff\xfe/tmp\nWebDriver BiDi listening on ws://127.0.0.1:4444/\nmore \x80\x81 output\r\ntrailing")
            .await
            .unwrap();
        drop(writer);

        assert_eq!(url_rx.await.unwrap(), "ws://127.0.0.1:4444/session");
        task.await.unwrap();
        let kept: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
        assert_eq!(kept.len(), 4, "{kept:?}");
        assert!(kept[0].contains("GTK warning"));
        assert!(kept[2].starts_with("more "));
        assert_eq!(kept[3], "trailing");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn proc_drop_reaps_and_removes_profile_async_and_sync_fallback() {
        // Inside a Tokio runtime: removal must happen asynchronously after the
        // process group has exited and off the async executor thread.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        std::fs::write(path.join("marker"), "data").unwrap();
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("60").process_group(0);
        let child = cmd.spawn().unwrap();
        let pid = child.id().unwrap();
        let (tx, rx) = oneshot::channel();
        let proc = Proc {
            pid,
            child: Some(child),
            profile: Some(HeldProfile::Temp(dir)),
            on_remove: Some(Box::new(move |trace| {
                let _ = tx.send(trace);
            })),
        };
        let caller_thread = std::thread::current().id();
        drop(proc);

        assert!(
            path.exists(),
            "profile {} was removed synchronously inside Drop::drop",
            path.display()
        );
        let trace = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .expect("timed out waiting for profile removal")
            .expect("removal hook dropped without firing");
        assert!(
            !trace.group_alive,
            "profile removed while process group {pid} was still alive"
        );
        assert_ne!(
            trace.thread_id, caller_thread,
            "profile removal ran on the async executor thread instead of spawn_blocking"
        );
        assert!(!group_alive(pid), "process group {pid} survived");
        assert!(
            !path.exists(),
            "profile {} survived async drop",
            path.display()
        );

        // Outside a Tokio runtime: synchronous fallback removes the TempDir too.
        let dir2 = tempfile::tempdir().unwrap();
        let path2 = dir2.path().to_path_buf();
        std::fs::write(path2.join("marker"), "data").unwrap();
        let mut cmd2 = tokio::process::Command::new("sleep");
        cmd2.arg("60").process_group(0);
        let child2 = cmd2.spawn().unwrap();
        let pid2 = child2.id().unwrap();
        let proc2 = Proc {
            pid: pid2,
            child: Some(child2),
            profile: Some(HeldProfile::Temp(dir2)),
            on_remove: None,
        };
        std::thread::spawn(move || drop(proc2)).join().unwrap();
        assert!(
            !path2.exists(),
            "profile {} survived sync drop",
            path2.display()
        );
    }
}
