#![recursion_limit = "256"]

//! A Firefox the model can drive.
//!
//! One tool, `browser`, over WebDriver BiDi: look at the page, click what is
//! there, type, scroll, read the text, run a script. The window stays open
//! between calls — a login, a cookie banner dismissed, a form half filled in
//! are all still true on the next call, which is the whole reason this is a
//! session and not a subprocess per action.
//!
//! ## Where this sits
//!
//! This is shape **C** from [RFC 0003](../../../docs/rfcs/0003-long-lived-sessions.md):
//! a native tool wearing the plugin-shaped interface. It implements
//! `bruh_core::tool::Tool` and nothing else; the registry holds
//! `Arc<dyn Tool>`, so the agent loop cannot tell it from a built-in, and will
//! not be able to tell it from a WASM plugin when there is a host for one. No
//! new capability, no ABI, no `exec` handed to a guest.
//!
//! Two decisions the RFC insists on and this respects: the **host owns the
//! socket** and drains it whether or not a command is in flight (see
//! [`bidi`]), and **cleanup happens in `Drop`**, because cancellation in this
//! codebase is a dropped future and nothing after the last await ever runs.

mod bidi;
mod compat;
mod firefox;
mod input;
mod keys;
pub mod live;
mod network;
pub mod profiles;
mod readiness;
mod refs;
mod remote;
mod session_cookies;
mod signin;
mod snapshot;
mod sqlite_snapshot;
#[cfg(all(unix, feature = "test-support"))]
pub mod testing;
mod ws;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use bruh_core::item::Image;
use bruh_core::tool::{Async, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut};
use bruh_secrets::{ResolvedField, SecretBroker, SecretTarget};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use zeroize::Zeroizing;

pub use live::{BrowserCatalog, LiveBrowser};

/// The coordinate space, and the screenshot, unless told otherwise. Wide enough
/// for a desktop layout, short enough that one screenshot is one screenful of
/// tokens.
const DEFAULT_VIEWPORT: (u32, u32) = (1280, 800);

/// Bounds for the viewport. Below this no desktop layout renders. Above the
/// edge no provider may fit images below, a provider could send the screenshot
/// scaled, and the screenshot is the coordinate space: every click read off it
/// would land somewhere else.
const VIEWPORT_MIN: u32 = 320;
const VIEWPORT_MAX: u32 = bruh_core::provider::IMAGE_EDGE_FLOOR;

/// Whether a viewport is one this tool will pin.
pub fn viewport_in_range((w, h): (u32, u32)) -> bool {
    (VIEWPORT_MIN..=VIEWPORT_MAX).contains(&w) && (VIEWPORT_MIN..=VIEWPORT_MAX).contains(&h)
}

/// A page can be a book. The model can scroll, or read the DOM with `eval`.
const PAGE_TEXT_MAX: usize = 8_000;

/// An `eval` result is a value, not a document.
const EVAL_MAX: usize = 4_000;

/// What code receives from `eval`, serialized. The model's 4,000 bytes are a
/// glance; a script scraping a results page needs the results, and cutting
/// a JSON string it is about to parse is breaking it. Bounded all the same:
/// past this the caller should ask the page for less, and is told so.
const EVAL_VALUE_MAX: usize = 512 * 1024;

/// Leave room within the script runtime's 1 MiB host-result limit. The
/// eval/text payload is bounded separately; page metadata can be arbitrarily large.
const EVAL_TEXT_RESULT_MAX: usize = 960 * 1024;

/// Loading is the one thing that legitimately takes a while.
const NAVIGATE_TIMEOUT: Duration = Duration::from_secs(60);

/// Typing is a keyDown, keyUp and two timing pauses per character. Pasting a
/// file into `text` would build a payload of millions of actions, and the
/// browser would be busy with it for minutes.
const TYPE_MAX: usize = 10_000;

/// A form is a handful of fields, not a spreadsheet.
const FILL_MAX: usize = 20;

/// Nothing means a triple click. A `count` of a million is a typo, and it is a
/// typo that would hold the pointer for an hour.
const CLICK_MAX: u32 = 3;

/// How long a screenshot on disk is worth keeping.
///
/// One file per action adds up: a day of driving a browser is hundreds of PNGs,
/// and nothing ever deletes them. The directory is a convenience for a human
/// looking at what the model saw, not a store, so it is swept once per browser
/// start.
const SHOTS_KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long meaningful DOM state must stay unchanged before it is trusted.
///
/// The watcher is armed before input, so a synchronous loading state and the
/// render that replaces it are both observed. A page which changes nothing pays
/// the same bounded grace rather than being photographed on the next tick.
const DOM_QUIET_MS: u64 = 500;
/// A clock, animation, or streaming feed must not hold one action forever.
const DOM_SETTLE_MAX_MS: u64 = 3_000;
/// Frequent enough to see a short-lived render, without repeatedly laying out a
/// large application on every animation frame.
const DOM_POLL_MS: u64 = 100;
/// Bound protocol waits too, allowing the sampler's final polling interval and
/// bounded paint wait after the three-second churn cap.
const DOM_SETTLE_TIMEOUT: Duration = Duration::from_millis(DOM_SETTLE_MAX_MS + 2 * DOM_POLL_MS);

/// Let an editor process input before believing its readback. Browser-use waits
/// for the same reason: framework state can rerender after the key call returns.
const INPUT_VERIFY_WAIT: Duration = Duration::from_millis(100);

/// How long to keep waiting when an action started a navigation.
///
/// The most common thing a click does is load a page, and the fixed settle is
/// nowhere near a page load. Photographing the outgoing page tells the model its
/// click did nothing, which is the one lie that makes it click twice.
const LOAD_WAIT: Duration = Duration::from_secs(8);

/// How often to ask whether the page has finished.
const LOAD_POLL: Duration = Duration::from_millis(150);

/// How long to let a wheel event actually move the page before reporting that
/// it did not.
const SCROLL_WAIT: Duration = Duration::from_millis(400);
const SCROLL_POLL: Duration = Duration::from_millis(40);

/// How many times the question may fail outright before giving up on it.
///
/// A page mid-navigation can refuse to answer for a moment, which is worth
/// retrying. But a failure is not evidence of loading — it is evidence that we
/// cannot tell — so it must not buy the same patience as a page that said
/// `loading`, or an unaskable page costs the full deadline on every action.
const LOAD_ASK_FAILURES: u32 = 3;

/// Startup settings shared by agent-local browsers, never their live state.
#[derive(Clone)]
struct Config {
    binary: PathBuf,
    profile: PathBuf,
    /// Captured at construction for the default base only; no profile I/O
    /// happens until this browser actually launches.
    maintenance_home: Option<PathBuf>,
    /// Default-base resolution still applies when HOME was absent (an empty
    /// captured home), but migration does not. Explicit overrides clear this.
    default_home: Option<PathBuf>,
    headless: bool,
    viewport: (u32, u32),
    load_wait: Duration,
    shots: PathBuf,
}

/// Capture the default's home without resolving a legacy profile or doing I/O.
/// Explicit bases never opt into owned-profile maintenance.
fn startup_profile(home: Option<PathBuf>, explicit: Option<PathBuf>) -> (PathBuf, Option<PathBuf>) {
    match explicit {
        Some(profile) => (profile, None),
        None => (
            home.as_deref()
                .unwrap_or(Path::new(""))
                .join(".bruh/browser/firefox/default"),
            home,
        ),
    }
}

/// First-use maintenance is best-effort. Resolve again afterwards: migration
/// may have moved the base, or retained the legacy one because it is in use.
fn maintain_owned_profile(home: &Path) -> (PathBuf, Option<String>) {
    let mut notes: Vec<String> = match profiles::migrate_owned(home) {
        Ok(notes) => notes
            .into_iter()
            .map(|note| format!("browser state: {note}"))
            .collect(),
        Err(error) => vec![format!("browser state migration: {error:#}")],
    };
    let removed = profiles::gc_owned(home);
    if removed != 0 {
        notes.push(format!(
            "browser state: removed {removed} abandoned browser profile(s)"
        ));
    }
    let note = (!notes.is_empty()).then(|| notes.join("\n"));
    (profiles::owned_profile(home), note)
}

/// Keep maintenance diagnostics and the launch's snapshot explanation in the
/// same first-result note, rather than printing from browser/core code.
fn launch_note(maintenance: Option<String>, launch: Option<String>) -> Option<String> {
    match (maintenance, launch) {
        (Some(maintenance), Some(launch)) => Some(format!("{maintenance}\n{launch}")),
        (maintenance, launch) => maintenance.or(launch),
    }
}

/// Screenshot paths must not collide between agents or bruh processes.
static SHOT_SEQ: AtomicU64 = AtomicU64::new(0);

/// BiDi sandbox realm for all tool-owned DOM scripts (`read_page`, `readiness`,
/// DOM settling, focus/scroll helpers, injected-secrets WeakSet). Keeps zero
/// page-visible globals in the page's main world while using Xray DOM access.
pub(crate) const TOOL_SANDBOX: &str = "bruh";

pub struct Browser {
    config: Arc<Config>,
    /// Target viewport requested at startup or via `set_viewport`.
    target_viewport: std::sync::Mutex<(u32, u32)>,
    /// The observed coordinate space and screenshot size. Starts at the
    /// configured size; updated after resizing the actual browser window.
    viewport: std::sync::Mutex<(u32, u32)>,
    /// The last screenshot handed to the model per context: its hash and path.
    /// Identical pixels in different tabs must still be sent independently.
    last_shot: tokio::sync::Mutex<HashMap<String, (u64, PathBuf)>>,
    /// The last element-list hash handed to the model per context.
    last_elements: tokio::sync::Mutex<HashMap<String, u64>>,
    /// Selecting a context and acting on it is one operation, including its
    /// output. Another call must not change the active tab halfway through.
    operation: tokio::sync::Mutex<()>,
    /// Per tab, which caller last changed its page: concurrent scripts share
    /// this browser, and one must not read a page another navigated to.
    owners: std::sync::Mutex<HashMap<String, TabOwners>>,
    /// `None` until the first call needs a browser. Starting Firefox at
    /// registration would put a window on the user's screen for a session that
    /// never asks for one.
    live: tokio::sync::Mutex<Option<Live>>,
    /// Mode and death notice from a browser that ended on its own, kept across
    /// failed or cancelled relaunch attempts until a new session succeeds or
    /// `close` resets the browser.
    pending_died: tokio::sync::Mutex<Option<Died>>,
    /// Where viewers find this browser and its forks, if a frontend shows it.
    catalog: Option<BrowserCatalog>,
    /// Control, recording and streams: what viewers share with the tool.
    shared: Arc<live::Shared>,
    /// Optional secret broker and bound agent name for out-of-band secret
    /// handle injection and output leak inspection (RFC 0029 §5).
    secrets: Option<(Arc<SecretBroker>, String)>,
}

impl Drop for Browser {
    fn drop(&mut self) {
        // An agent deleted takes its browser out of every viewer's list.
        self.shared.changed();
    }
}

/// A running browser: the actor's handle, the tab, and the process itself.
///
/// Dropping this is what closes Firefox — `Proc` kills the group.
struct Live {
    client: bidi::Client,
    context: String,
    headless: bool,
    ignore_https_errors: bool,
    fresh_profile: bool,
    persistent: bool,
    _proc: firefox::Proc,
    /// Said once, on the first result, and then forgotten. A session that had
    /// to do something surprising to start should say so where the model and
    /// the user will both see it — and not on every call after that.
    note: Option<String>,
}

/// What is left of a browser that ended on its own: how it was running, and
/// why it stopped.
struct Died {
    headless: bool,
    ignore_https_errors: bool,
    fresh_profile: bool,
    persistent: bool,
    why: Option<String>,
}

/// The note a new browser starts with: why there is a new one at all, when
/// one ended on its own, ahead of whatever the launch itself had to say.
/// The first console check's answer. Recording starts then, because a
/// recording browser reads every value a page logs (see `bidi::CONSOLE_EVENT`).
const CONSOLE_STARTED: &str =
    "console: recording started with this check; earlier output was not recorded";

fn restarted(died: Option<&Died>, headless: bool, launch: Option<String>) -> Option<String> {
    let Some(died) = died else { return launch };
    let why = died.why.as_deref().unwrap_or("no reason recorded");
    let said = format!(
        "the previous browser ended ({why}) — started a new {} one; its tabs, pages and logins are gone",
        mode(headless)
    );
    Some(match launch {
        Some(launch) => format!("{said}\n{launch}"),
        None => said,
    })
}

/// A text control after a verified edit.
struct Edited {
    value: String,
    /// A password field: compared in full, never printed.
    secret: bool,
    /// Injected from a `bruh_secret_*` handle: neither value nor length may be shown.
    secret_handle: bool,
    /// Where the edit landed, as `aim` described it.
    told: String,
}

impl Edited {
    /// The value as the model should see it. Quoted where whitespace and
    /// newlines would otherwise be invisible; masked when it is a password,
    /// because the result goes into a transcript and a session file.
    fn shown(&self, quoted: bool) -> String {
        if self.secret_handle {
            "(secret field, not shown)".to_string()
        } else if self.secret {
            format!(
                "a sensitive field ({} characters, not shown)",
                self.value.chars().count()
            )
        } else if quoted {
            serde_json::to_string(&self.value).unwrap_or_default()
        } else {
            self.value.clone()
        }
    }
}

impl Browser {
    /// The tool, if there is a Firefox on this machine to drive.
    ///
    /// Advertising a browser tool with no browser behind it costs the model a
    /// round trip to find out, so the frontend registers this only when it
    /// answers `Some` — the same bargain `bash` makes with `sudo`.
    pub fn detect() -> Option<Browser> {
        let binary = match std::env::var_os("BRUH_FIREFOX") {
            Some(explicit) => PathBuf::from(explicit),
            None => {
                let path = std::env::var_os("PATH")?;
                find_binary(&path)?
            }
        };
        Some(Browser::at(binary))
    }

    /// The tool for a known binary, configured from the environment.
    /// The tool for a binary the user named.
    ///
    /// Resolved through `PATH` when it is a bare name, and an error when it is
    /// not there: someone who asked for `--browser firefox-nightly` and got no
    /// browser tool would have to guess why.
    pub fn named(binary: PathBuf) -> Result<Browser> {
        let resolved = if binary.components().count() > 1 || binary.is_file() {
            binary.clone()
        } else {
            let path = std::env::var_os("PATH").unwrap_or_default();
            std::env::split_paths(&path)
                .map(|dir| dir.join(&binary))
                .find(|candidate| candidate.is_file())
                .ok_or_else(|| anyhow!("no `{}` on PATH", binary.display()))?
        };
        Ok(Browser::at(resolved))
    }

    pub fn at(binary: PathBuf) -> Browser {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let explicit = std::env::var_os("BRUH_FIREFOX_PROFILE").map(PathBuf::from);
        let default_home = explicit.is_none().then(|| home.clone().unwrap_or_default());
        let (profile, maintenance_home) = startup_profile(home.clone(), explicit);
        Self::from_config(
            Arc::new(Config {
                binary,
                profile,
                maintenance_home,
                default_home,
                headless: headless(std::env::var("BRUH_BROWSER_HEADLESS").ok().as_deref()),
                viewport: std::env::var("BRUH_BROWSER_VIEWPORT")
                    .ok()
                    .and_then(|v| viewport(&v))
                    .filter(|&size| viewport_in_range(size))
                    .unwrap_or(DEFAULT_VIEWPORT),
                load_wait: LOAD_WAIT,
                shots: home.unwrap_or_default().join(".bruh").join("screenshots"),
            }),
            None,
        )
    }

    fn from_config(config: Arc<Config>, catalog: Option<BrowserCatalog>) -> Browser {
        Browser {
            target_viewport: std::sync::Mutex::new(config.viewport),
            viewport: std::sync::Mutex::new(config.viewport),
            config,
            last_shot: tokio::sync::Mutex::new(HashMap::new()),
            last_elements: tokio::sync::Mutex::new(HashMap::new()),
            operation: tokio::sync::Mutex::new(()),
            owners: std::sync::Mutex::new(HashMap::new()),
            live: tokio::sync::Mutex::new(None),
            pending_died: tokio::sync::Mutex::new(None),
            shared: Arc::new(live::Shared::new(catalog.clone())),
            catalog,
            secrets: None,
        }
    }

    /// An independent, unstarted browser with the same startup configuration.
    /// No live state is inherited, and no I/O, process or task starts here.
    /// A fork stays in its parent's catalog's reach, but is listed only once
    /// it is registered under an agent's name.
    pub fn fork(&self) -> Browser {
        let mut forked = Self::from_config(self.config.clone(), self.catalog.clone());
        forked.secrets = self.secrets.clone();
        forked
    }

    /// Enable out-of-band secret handle injection and output leak inspection
    /// bound to the `"root"` agent (RFC 0029 §5).
    pub fn with_secrets(self, broker: Arc<SecretBroker>) -> Browser {
        self.with_secrets_for_agent(broker, "root")
    }

    /// Enable out-of-band secret handle injection and output leak inspection
    /// bound to `agent` (RFC 0029 §5).
    pub fn with_secrets_for_agent(
        mut self,
        broker: Arc<SecretBroker>,
        agent: impl Into<String>,
    ) -> Browser {
        self.secrets = Some((broker, agent.into()));
        self
    }

    /// Let viewers find this browser and every agent's fork of it (RFC 0026).
    /// The frontend registers the result under the root's name once it is in
    /// an `Arc`; forks register themselves. Such a browser also launches ready
    /// to be watched and recorded: the page recorder, the events viewers
    /// follow, and Firefox's chrome context for native streaming.
    pub fn with_catalog(self, catalog: BrowserCatalog) -> Browser {
        let mut browser = self;
        browser.shared = Arc::new(live::Shared::new(Some(catalog.clone())));
        browser.catalog = Some(catalog);
        browser
    }

    /// Start Firefox for a viewer, leaving the launch's note for the model's
    /// first result rather than spending it here.
    async fn ensure_started(&self) -> Result<()> {
        let (_, _, note) = self.session(None, None, None, None).await?;
        if note.is_some()
            && let Some(live) = self.live.lock().await.as_mut()
        {
            live.note = note;
        }
        Ok(())
    }

    /// The base profile to clone on each launch. Firefox never opens this
    /// directory, and changes in a running browser are not written back.
    pub fn with_profile(mut self, profile: PathBuf) -> Browser {
        let config = Arc::make_mut(&mut self.config);
        config.profile = profile;
        config.maintenance_home = None;
        config.default_home = None;
        self
    }

    /// The coordinate space, and therefore the screenshot size. The advertised
    /// description is derived from this, so the model is never told a size the
    /// screenshots do not have.
    pub fn with_viewport(mut self, width: u32, height: u32) -> Browser {
        Arc::make_mut(&mut self.config).viewport = (width, height);
        *self
            .target_viewport
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = (width, height);
        *self.viewport.get_mut().unwrap_or_else(|e| e.into_inner()) = (width, height);
        self
    }

    fn target_viewport(&self) -> (u32, u32) {
        *self
            .target_viewport
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn set_observed_viewport(&self, observed: (u32, u32)) {
        *self.viewport.lock().unwrap_or_else(|e| e.into_inner()) = observed;
    }

    /// The viewport now: the observed size, or the configured one before launch.
    fn current_viewport(&self) -> (u32, u32) {
        *self.viewport.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Where the human-readable copy of each screenshot lands.
    pub fn with_shots_in(mut self, shots: PathBuf) -> Browser {
        Arc::make_mut(&mut self.config).shots = shots;
        self
    }

    pub fn with_headless(mut self, headless: bool) -> Browser {
        Arc::make_mut(&mut self.config).headless = headless;
        self
    }

    /// How long an action may wait for a page load it started, before
    /// photographing whatever is there.
    pub fn with_load_wait(mut self, load_wait: Duration) -> Browser {
        Arc::make_mut(&mut self.config).load_wait = load_wait;
        self
    }

    /// Evaluate a script in the `"bruh"` BiDi sandbox realm for integration
    /// tests verifying sandbox-only state without polluting the main world.
    #[cfg(feature = "test-support")]
    pub async fn eval_sandbox_for_test(&self, tab: usize, script: &str) -> Result<Value> {
        let _operation = self.operation.lock().await;
        let (client, _, _) = self.session(None, None, None, None).await?;
        let context = self.tab_context(&client, tab).await?;
        let remote =
            evaluate_in(&client, &context, script, remote::DEPTH, Some(TOOL_SANDBOX)).await?;
        Ok(remote::plain(&remote, EVAL_VALUE_MAX).value)
    }

    /// Called only after a valid action needs to launch, never at registration,
    /// agent fork, close or argument validation. The captured home is the only
    /// authority here; changes to the process environment cannot retarget it.
    async fn launch_profile(&self) -> (PathBuf, Option<String>) {
        let Some(home) = self.config.default_home.clone() else {
            return (self.config.profile.clone(), None);
        };
        let maintain = self.config.maintenance_home.is_some();
        let captured_home = home.clone();
        match tokio::task::spawn_blocking(move || {
            if maintain {
                maintain_owned_profile(&captured_home)
            } else {
                (profiles::owned_profile(&captured_home), None)
            }
        })
        .await
        {
            Ok(prepared) => prepared,
            Err(error) => (
                profiles::owned_profile(&home),
                Some(format!("browser state maintenance: {error}")),
            ),
        }
    }

    /// The session, started if this is the first call that needs it.
    ///
    /// Returns a handle rather than a guard. The operation lock, not the live
    /// state lock, keeps selecting a tab and executing a call indivisible.
    async fn session(
        &self,
        requested_headless: Option<bool>,
        requested_ignore_https_errors: Option<bool>,
        requested_fresh_profile: Option<bool>,
        requested_persistent: Option<bool>,
    ) -> Result<(bidi::Client, String, Option<String>)> {
        let mut live = self.live.lock().await;
        let mut pending_died = self.pending_died.lock().await;

        // A window the user closed, or a browser that crashed: the actor is
        // gone and the handle is a corpse. Start another rather than reporting
        // a dead session the model can do nothing about — in the mode it was
        // in, and saying so. A window the user was watching that comes back
        // headless is a window that vanished, and a login that silently no
        // longer holds looks like the site's fault.
        if live.as_ref().is_some_and(|l| l.client.is_closed()) {
            *pending_died = live.take().map(|l| Died {
                headless: l.headless,
                ignore_https_errors: l.ignore_https_errors,
                fresh_profile: l.fresh_profile,
                persistent: l.persistent,
                why: l.client.ended(),
            });
        }

        if let (Some(live), Some(requested)) = (live.as_ref(), requested_headless)
            && live.headless != requested
        {
            bail!(
                "browser is already running {}; call `close` before requesting {}",
                mode(live.headless),
                mode(requested)
            );
        }

        if let (Some(live), Some(requested)) = (live.as_ref(), requested_ignore_https_errors)
            && live.ignore_https_errors != requested
        {
            bail!(
                "browser is already running with ignore_https_errors={}; call `close` before requesting ignore_https_errors={requested}",
                live.ignore_https_errors
            );
        }

        if let (Some(live), Some(requested)) = (live.as_ref(), requested_fresh_profile)
            && live.fresh_profile != requested
        {
            bail!(
                "browser is already running with fresh_profile={}; call `close` before requesting fresh_profile={requested}",
                live.fresh_profile
            );
        }

        if let (Some(live), Some(requested)) = (live.as_ref(), requested_persistent)
            && live.persistent != requested
        {
            bail!(
                "browser is already running with persistent={}; call `close` before requesting persistent={requested}",
                live.persistent
            );
        }

        let fresh = live.is_none();
        if fresh {
            self.last_shot.lock().await.clear();
            self.last_elements.lock().await.clear();
            self.owners
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            let headless = requested_headless
                .or(pending_died.as_ref().map(|d| d.headless))
                .unwrap_or(self.config.headless);
            let ignore_https_errors = requested_ignore_https_errors
                .or(pending_died.as_ref().map(|d| d.ignore_https_errors))
                .unwrap_or(false);
            let fresh_profile = requested_fresh_profile
                .or(pending_died.as_ref().map(|d| d.fresh_profile))
                .unwrap_or(false);
            let persistent = requested_persistent
                .or(pending_died.as_ref().map(|d| d.persistent))
                .unwrap_or(false);
            // An explicit empty launch must not inspect or maintain either the
            // configured base or the personal source it may be linked to.
            let (profile, maintenance_note) = if fresh_profile {
                (self.config.profile.clone(), None)
            } else {
                self.launch_profile().await
            };
            let target_vp = self.target_viewport();
            let launched = firefox::launch(&firefox::Config {
                binary: self.config.binary.clone(),
                profile,
                fresh_profile,
                persistent,
                headless,
                viewport: target_vp,
                // Only a watchable browser keeps no back-forward cache its
                // recorder cannot hear, and only a streaming one needs its
                // chrome context scriptable.
                watchable: self.shared.watchable(),
                system_access: self.shared.streams(),
            })
            .await?;
            let (sink, source) = ws::connect(&launched.ws)
                .await
                .with_context(|| format!("connecting to {}", launched.ws))?;
            let session =
                bidi::Session::start(sink, source, target_vp, ignore_https_errors).await?;
            self.set_observed_viewport(session.viewport);
            // A natively clean Firefox needs nothing injected: its remote
            // agent was started as "not browser automation", so
            // navigator.webdriver is already what a real browser reports.
            if !launched.native_agent {
                compat::install(&session).await?;
            }
            let cookie_note =
                session_cookies::restore(&session.client, launched.session_cookies).await?;
            // Subscribing to `contextCreated` replays the contexts that already
            // exist, so everything reported up to here is a tab that was open
            // before this session began — including the one it is bound to.
            // Announcing those as newly opened sends the model looking for a
            // tab that has been there all along.
            let _ = session.client.tabs().await;
            if self.shared.watchable() {
                live::attach(&session.client, &self.shared).await;
            }
            let died = pending_died.take();
            *live = Some(Live {
                client: session.client,
                context: session.context,
                headless,
                ignore_https_errors,
                fresh_profile,
                persistent,
                _proc: launched.proc,
                note: restarted(
                    died.as_ref(),
                    headless,
                    launch_note(launch_note(maintenance_note, launched.note), cookie_note),
                ),
            });

            // Once per browser, off the hot path, and never fatal: an
            // unwritable screenshots directory is not a reason to refuse to
            // drive a browser.
            let shots = self.config.shots.clone();
            tokio::task::spawn_blocking(move || {
                prune(&shots, std::time::SystemTime::now(), SHOTS_KEEP);
            });
        }

        let started = live.as_mut().expect("just started");
        let session = (
            started.client.clone(),
            started.context.clone(),
            started.note.take(),
        );
        // After the lock, so a viewer asked to look finds it running.
        drop(live);
        if fresh {
            self.shared.changed();
        }
        Ok(session)
    }

    /// What a call amounts to, before anything is started.
    ///
    /// Arguments are resolved here and nowhere else, so a malformed call is
    /// refused without launching a 300MB browser to reject it — and so every
    /// argument rule is testable without one.
    fn plan(&self, args: &Args) -> Result<Plan> {
        if let Some(condition) = &args.wait_for {
            condition.validate()?;
        }
        if args.timeout_ms.is_some_and(|ms| ms > 30_000) {
            bail!("`timeout_ms` must be between 0 and 30000");
        }
        if (args.wait_for.is_some() || args.timeout_ms.is_some())
            && matches!(args.action, Action::Tabs | Action::NewTab | Action::Close)
        {
            bail!("`wait_for` and `timeout_ms` need a tab-scoped action");
        }
        if matches!(args.action, Action::Tabs | Action::NewTab) && args.screenshot == Some(true) {
            bail!(
                "`{}` is session-wide and does not accept `screenshot: true`; use action `screenshot` with a tab index",
                if matches!(args.action, Action::Tabs) {
                    "tabs"
                } else {
                    "new_tab"
                }
            );
        }
        if args.filter.as_deref() == Some("main") && !matches!(args.action, Action::Text) {
            bail!("filter `main` is for `text`");
        }
        Ok(match args.action {
            Action::Close => Plan::Close,
            Action::Navigate => Plan::Navigate(url(need(args.url.as_deref(), "navigate", "url")?)),
            Action::Back => Plan::Traverse(-1),
            Action::Forward => Plan::Traverse(1),
            Action::Reload => Plan::Reload,
            Action::Screenshot => Plan::Screenshot,
            Action::Click => {
                let at = target(args, "click")?;
                let name = args.button.as_deref().unwrap_or("left");
                let button = input::button(name)
                    .ok_or_else(|| anyhow!("`{name}` is not a button: left, middle or right"))?;
                let count = args.count.unwrap_or(1);
                if count > CLICK_MAX {
                    bail!("`count` is {count}; at most {CLICK_MAX} clicks in one call");
                }
                Plan::Click {
                    at,
                    button,
                    count,
                    verb: match (name, count) {
                        ("left", 0 | 1) => "clicked".to_string(),
                        (_, 0 | 1) => format!("{name}-clicked"),
                        _ => format!("{name}-clicked {count} times"),
                    },
                }
            }
            Action::Move => Plan::Move {
                at: target(args, "move")?,
            },
            Action::ReadPage => {
                let scope = match args.filter.as_deref() {
                    None | Some("page" | "all" | "interactive") => refs::Scope::Page,
                    Some("viewport") => refs::Scope::Viewport,
                    Some("focused") => refs::Scope::Focused,
                    Some(other) => bail!("`{other}` is not a filter: page, viewport or focused"),
                };
                let max_items = args.max_items.unwrap_or(refs::MAX_ELEMENTS);
                if !(1..=refs::MAX_ELEMENTS).contains(&max_items) {
                    bail!("`max_items` must be 1–{}", refs::MAX_ELEMENTS);
                }
                if args.cursor.is_some() && (args.filter.is_some() || args.root_ref.is_some()) {
                    bail!(
                        "continue with `cursor` and optionally `max_items`, without `filter` or `root_ref`"
                    );
                }
                if args
                    .cursor
                    .as_ref()
                    .is_some_and(|cursor| cursor.trim().is_empty())
                {
                    bail!("`cursor` is empty; start a fresh read_page without cursor");
                }
                if scope == refs::Scope::Focused && args.root_ref.is_some() {
                    bail!("use either filter=focused or root_ref to select the read scope");
                }
                let read = refs::Read {
                    scope,
                    root_ref: args.root_ref.clone(),
                    cursor: args.cursor.clone(),
                    max_items,
                };
                // Validate root syntax before launching a browser.
                let _ = refs::read_snapshot(&read)?;
                Plan::ReadPage(read)
            }
            Action::ScrollTo => Plan::ScrollTo(reference(args, "scroll_to")?),
            Action::FormInput => Plan::FormInput {
                reference: reference(args, "form_input")?,
                value: need(args.value.clone(), "form_input", "value")?,
            },
            Action::FormFill => {
                let given = need(args.fields.clone(), "form_fill", "fields")?;
                if given.is_empty() {
                    bail!("`fields` is empty, so there is nothing to fill");
                }
                if given.len() > FILL_MAX {
                    bail!("{} fields; at most {FILL_MAX} in one call", given.len());
                }
                Plan::FormFill(given.into_iter().map(|f| (f.reference, f.value)).collect())
            }
            Action::Drag => {
                let (x, y) = point(args, "drag")?;
                Plan::Drag {
                    x,
                    y,
                    to_x: need(args.to_x, "drag", "to_x")?,
                    to_y: need(args.to_y, "drag", "to_y")?,
                }
            }
            Action::Type => {
                let text = need(args.text.as_deref(), "type", "text")?;
                if text.is_empty() {
                    bail!("`text` is empty, so there is nothing to type");
                }
                let length = text.chars().count();
                if length > TYPE_MAX {
                    bail!(
                        "`text` is {length} characters; at most {TYPE_MAX} can be typed in one call"
                    );
                }
                Plan::Type {
                    text: text.to_string(),
                    reference: args.reference.clone(),
                }
            }
            Action::Key => {
                let spec = need(args.keys.as_deref(), "key", "keys")?;
                Plan::Key {
                    chord: keys::parse(spec)?,
                    spec: spec.to_string(),
                }
            }
            Action::Scroll => {
                let (delta_x, delta_y) = (args.delta_x.unwrap_or(0), args.delta_y.unwrap_or(0));
                if delta_x == 0 && delta_y == 0 {
                    bail!("scroll needs `delta_y` (positive scrolls down) or `delta_x`");
                }
                // Centre by default: a scroll has to happen over something
                // scrollable, and the middle of the viewport is the page.
                let (w, h) = self.current_viewport();
                Plan::Scroll {
                    x: args.x.unwrap_or(i64::from(w / 2)),
                    y: args.y.unwrap_or(i64::from(h / 2)),
                    delta_x,
                    delta_y,
                }
            }
            Action::Text => Plan::Text {
                main: match args.filter.as_deref() {
                    None | Some("page") => false,
                    Some("main") => true,
                    Some(other) => bail!("`{other}` is not a text filter: page or main"),
                },
            },
            Action::Tabs => Plan::Tabs,
            Action::NewTab => Plan::NewTab,
            Action::SetViewport => {
                let spec = need(args.viewport.as_deref(), "set_viewport", "viewport")?;
                let (w, h) = viewport(spec).ok_or_else(|| {
                    anyhow!("set_viewport needs `viewport` as WIDTHxHEIGHT, e.g. 1920x1080; got {spec:?}")
                })?;
                if !viewport_in_range((w, h)) {
                    bail!(
                        "viewport {w}x{h} is out of range: each side must be {VIEWPORT_MIN} to {VIEWPORT_MAX} CSS pixels"
                    );
                }
                Plan::SetViewport(w, h)
            }
            Action::Tab => Plan::Tab(need(args.index, "tab", "index")?),
            Action::Eval => Plan::Eval(need(args.script.as_deref(), "eval", "script")?.to_string()),
            Action::Console => Plan::Console,
        })
    }

    /// Turn a target into the point an action will happen at.
    ///
    /// Both kinds end as a real click at a real coordinate — a ref is resolved
    /// through the page, not clicked through it, because `el.click()` reaches an
    /// element a user could not reach and calls that success.
    async fn aim(&self, client: &bidi::Client, context: &str, at: &Target) -> Result<Aim> {
        match at {
            Target::Point { x, y } => {
                // Asked before the action, because that is when it is true.
                let hit = element_at(client, context, *x, *y).await;
                Ok(Aim {
                    x: *x,
                    y: *y,
                    told: format!("({x}, {y}){}", landed(&hit)),
                    file: false,
                })
            }
            Target::Ref(name) => {
                let raw = eval(client, context, &refs::resolve(name)?).await?;
                match refs::parse_where(&raw)? {
                    refs::Where::Gone(why) => {
                        bail!("{name}: {why} — `read_page` again for fresh refs")
                    }
                    // Refused rather than clicked. Clicking whatever is on top
                    // is not what was asked, and the model needs to deal with
                    // the thing in the way — which it can only do if told.
                    refs::Where::At {
                        covered_by: Some(by),
                        what,
                        ..
                    } => bail!(
                        "{name} ({what}) is under {by} — deal with that first,                          or click by coordinate to go through it anyway"
                    ),
                    refs::Where::At {
                        x, y, what, file, ..
                    } => Ok(Aim {
                        x,
                        y,
                        told: format!("{name} — {what} at ({x}, {y})"),
                        file,
                    }),
                }
            }
        }
    }

    /// Type into a referenced text control, read it back, and retry once when a
    /// framework discarded the whole edit.
    ///
    /// Newlines are the awkward part, and the two callers want opposite things.
    /// `form_input` sets a value, so a newline is a line break (Shift+Enter):
    /// plain Enter in a composer sends and clears, which turns a three-paragraph
    /// value into three submissions and leaves the last paragraph behind.
    /// `type` presses keys, so a newline is Enter — that is how a search box is
    /// submitted. Either way a key the page acted on cannot be pressed twice,
    /// so nothing with a newline in it is ever retried.
    async fn edit_text_control(
        &self,
        client: &bidi::Client,
        context: &str,
        reference: &str,
        text: &str,
        selection: refs::TextSelection,
    ) -> Result<Edited> {
        self.edit_text_control_inner(client, context, reference, text, selection, false)
            .await
    }

    async fn edit_text_control_inner(
        &self,
        client: &bidi::Client,
        context: &str,
        reference: &str,
        text: &str,
        selection: refs::TextSelection,
        is_secret_handle: bool,
    ) -> Result<Edited> {
        let replace = selection == refs::TextSelection::All;
        // Keep the real-user reachability check, but do not click to focus. A
        // click can rebuild a custom editor before the keys arrive.
        let target = Target::Ref(reference.to_string());
        let aimed = self.aim(client, context, &target).await?;
        let focus_script = if is_secret_handle {
            refs::focus_secret_text(reference, selection)?
        } else {
            refs::focus_text(reference, selection)?
        };
        let raw = eval(client, context, &focus_script).await?;
        let focused = refs::parse_focus(&raw)?;
        if is_secret_handle && self.shared.watchable() {
            mark_secret_in_recorder(client, context, reference).await?;
        }
        let before = Zeroizing::new(focused.value);
        let breaks = text.contains('\n') || text.contains('\r');
        let mut attempts = 0;

        // Refused before a single key is sent: Firefox drops the newline and
        // submits the form around the input, so there is no half-typed state
        // to describe and nothing the model would have wanted.
        if replace && breaks && focused.single_line {
            bail!(
                "{reference} is a single-line field and cannot hold a newline — Enter there \
                 submits the form around it. Set a value without newlines, or `type` the text \
                 and `key` Enter deliberately"
            );
        }

        // What has to be observable afterwards. A `type` whose last key is
        // Enter can legitimately leave the field empty — the page submitted or
        // cleared it — so only the text after the last newline is verifiable.
        let wanted = if replace {
            text
        } else {
            text.rsplit(['\n', '\r']).next().unwrap_or_default()
        };

        loop {
            attempts += 1;
            let actions = if replace {
                input::replace_focused_text(text)
            } else {
                input::type_text(text)
            };
            // The scheduled pauses are legitimate work, not an unresponsive
            // browser. Keep the normal response budget after they finish too.
            let timeout = bidi::DEFAULT_TIMEOUT.saturating_add(input::duration(&actions));
            client
                .call_within(
                    "input.performActions",
                    json!({ "context": context, "actions": actions }),
                    timeout,
                )
                .await?;

            // Keyboard input already sent trusted input events. A text input's
            // native change belongs to blur; inventing one here can commit a
            // framework field twice or rerender it before the caller leaves it.
            tokio::time::sleep(INPUT_VERIFY_WAIT).await;
            let raw = eval(client, context, &refs::text_value(reference)?)
                .await
                .with_context(|| {
                    format!("typing was attempted in {reference}, but readback failed")
                })?;
            let read = refs::parse_readback(&raw).with_context(|| {
                format!("typing was attempted in {reference}, but the field could not be read back")
            })?;
            let after = Zeroizing::new(read.value);
            // Compared in full, shown only if it is not a password: the result
            // is written to the transcript and the session file.
            let masked = |value: &str| {
                format!(
                    "a sensitive field ({} characters, not shown)",
                    value.chars().count()
                )
            };
            let quoted = |value: &str| -> Result<String> {
                Ok(if read.secret {
                    masked(value)
                } else {
                    serde_json::to_string(value)?
                })
            };
            let expected_text = if read.content_editable {
                Zeroizing::new(
                    text.replace('\u{00a0}', " ")
                        .replace("\r\n", "\n")
                        .trim()
                        .to_string(),
                )
            } else {
                Zeroizing::new(text.replace("\r\n", "\n"))
            };
            let expected_wanted = if read.content_editable {
                Zeroizing::new(
                    wanted
                        .replace('\u{00a0}', " ")
                        .replace("\r\n", "\n")
                        .trim()
                        .to_string(),
                )
            } else {
                Zeroizing::new(wanted.replace("\r\n", "\n"))
            };
            let landed = if replace {
                after.as_str() == expected_text.as_str()
            } else {
                expected_wanted.is_empty()
                    || (after.as_str() != before.as_str()
                        && after.contains(expected_wanted.as_str()))
            };
            if landed {
                return Ok(Edited {
                    value: if is_secret_handle {
                        String::new()
                    } else {
                        after.to_string()
                    },
                    secret: read.secret || is_secret_handle,
                    secret_handle: is_secret_handle,
                    told: aimed.told,
                });
            }

            // Retrying a replacement is safe because it selects everything.
            // Appending is safe only if literally nothing changed; otherwise a
            // retry could duplicate the part which did land. And neither is
            // safe once a newline was pressed: the page may have submitted on
            // it, and a second attempt submits again.
            if attempts == 1
                && !breaks
                && selection != refs::TextSelection::Preserve
                && (replace || after.as_str() == before.as_str())
            {
                let retry_script = if is_secret_handle {
                    refs::focus_secret_text(reference, selection)?
                } else {
                    refs::focus_text(reference, selection)?
                };
                let raw = eval(client, context, &retry_script).await?;
                refs::parse_text_value(&raw)?;
                continue;
            }

            if is_secret_handle {
                bail!(
                    "typing did not stick in {reference} after {attempts} attempt(s) (secret value not shown); key events were sent{}, so inspect it before retrying",
                    if breaks {
                        " and it was not retried, because a page which acted on the newline would act twice"
                    } else {
                        ""
                    },
                );
            }

            bail!(
                "typing did not stick in {reference} after {attempts} attempt(s): requested {}, field reads {}; key events were sent{}, so inspect it before retrying",
                quoted(text)?,
                quoted(&after)?,
                if breaks {
                    " and it was not retried, because a page which acted on the newline would act twice"
                } else {
                    ""
                },
            );
        }
    }

    /// Set one form control, using verified user input when text is involved.
    async fn set_form_control(
        &self,
        client: &bidi::Client,
        context: &str,
        reference: &str,
        value: &Value,
        cwd: &Path,
    ) -> Result<String> {
        let raw = eval(client, context, &refs::form_input(reference, value)?).await?;
        match refs::parse_form_input(&raw)? {
            refs::FormInput::Set(set) => Ok(set),
            refs::FormInput::Replace(text) => self
                .edit_text_control(client, context, reference, &text, refs::TextSelection::All)
                .await
                .map(|edited| edited.shown(false)),
            refs::FormInput::File { multiple } => {
                set_files(client, context, reference, value, multiple, cwd).await
            }
        }
    }

    /// Remember the last targeted tab for the global tab listing.
    async fn switch_to(&self, context: String) {
        let changed = match self.live.lock().await.as_mut() {
            Some(live) if live.context != context => {
                live.context = context;
                true
            }
            _ => false,
        };
        if changed {
            self.shared.changed();
        }
    }

    /// Keep result-suppression state bounded by the currently open tabs, even
    /// if a close event was missed or a global tabs call returns early.
    async fn reconcile_output_caches(&self, tree: &Value) {
        let contexts: std::collections::HashSet<&str> = tree["contexts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tab| tab["context"].as_str())
            .collect();
        self.last_shot
            .lock()
            .await
            .retain(|context, _| contexts.contains(context.as_str()));
        self.last_elements
            .lock()
            .await
            .retain(|context, _| contexts.contains(context.as_str()));
    }

    /// Resolve a call's index afresh. Never silently drive a different tab
    /// when the requested one is missing or disappears during an action.
    async fn tab_context(&self, client: &bidi::Client, index: usize) -> Result<String> {
        let tree = client.call("browsingContext.getTree", json!({})).await?;
        self.reconcile_output_caches(&tree).await;
        let tabs = tree["contexts"].as_array().cloned().unwrap_or_default();
        let context = tabs
            .get(index)
            .and_then(|tab| tab["context"].as_str())
            .ok_or_else(|| {
                anyhow!(
                    "there is no tab {index}; {} open, and `tabs` lists them",
                    tabs.len()
                )
            })?
            .to_string();
        bidi::Session::on(client.clone(), context.clone())
            .pin_dpr()
            .await?;
        self.switch_to(context.clone()).await;
        Ok(context)
    }

    /// Carry out a resolved plan against one tab: what the model reads, and
    /// for the reads and `eval` what code receives beyond the common fields.
    ///
    /// All input, reads, and resulting output stay on this resolved context.
    async fn execute(
        &self,
        plan: &Plan,
        client: &bidi::Client,
        context: &str,
        cwd: &Path,
        secret_exec: Option<&SecretExec<'_>>,
    ) -> Result<(String, Option<Code>)> {
        let perform = |actions: Value| {
            let client = client.clone();
            let context = context.to_string();
            async move {
                client
                    .call(
                        "input.performActions",
                        json!({ "context": context, "actions": actions }),
                    )
                    .await
            }
        };

        if matches!(
            plan,
            Plan::Click { .. }
                | Plan::Move { .. }
                | Plan::Drag { .. }
                | Plan::Type { .. }
                | Plan::Key { .. }
                | Plan::Scroll { .. }
                | Plan::FormInput { .. }
                | Plan::FormFill(_)
        ) {
            focus_page(client, context).await?;
        }
        let mut code = None;
        let happened = match plan {
            Plan::Close | Plan::NewTab => unreachable!("handled above"),
            Plan::Navigate(url) => {
                client
                    .call_within(
                        "browsingContext.navigate",
                        json!({ "context": context, "url": url, "wait": "interactive" }),
                        NAVIGATE_TIMEOUT,
                    )
                    .await?;
                format!("navigated to {url}")
            }
            Plan::Traverse(delta) => {
                client
                    .call(
                        "browsingContext.traverseHistory",
                        json!({ "context": context, "delta": delta }),
                    )
                    .await?;
                if *delta < 0 {
                    "went back"
                } else {
                    "went forward"
                }
                .to_string()
            }
            Plan::Reload => {
                client
                    .call_within(
                        "browsingContext.reload",
                        json!({ "context": context, "wait": "interactive" }),
                        NAVIGATE_TIMEOUT,
                    )
                    .await?;
                "reloaded".to_string()
            }
            Plan::Screenshot => "screenshot".to_string(),
            Plan::Click {
                at,
                button,
                count,
                verb,
            } => {
                let aim = self.aim(client, context, at).await?;
                // The native file picker is a dialog no protocol reaches, and
                // the session would sit behind it. The way to a file input is
                // to hand it paths.
                if aim.file {
                    bail!(
                        "{} is a file input — a click opens a native file dialog nothing here \
                         can drive. Use form_input with the path (or a list of paths) as the value",
                        aim.told
                    );
                }
                let target = spot(client, context, aim.x, aim.y).await;
                if target.lost.is_some() {
                    bail!("the frame under the click could not be addressed; no click was sent");
                }
                let (to, x, y) = route(client, &target).await;
                client
                    .call(
                        "input.performActions",
                        json!({
                            "context": to,
                            "actions": input::click(x, y, *button, *count),
                        }),
                    )
                    .await?;
                format!("{verb} {}", aim.told)
            }
            Plan::Move { at } => {
                let aim = self.aim(client, context, at).await?;
                perform(input::move_to(aim.x, aim.y)).await?;
                format!("moved to {}", aim.told)
            }
            Plan::ReadPage(read) => {
                let raw = eval(client, context, &refs::read_snapshot(read)?).await?;
                let listed = refs::parse_read(&raw, read.scope)?;
                code = Some(Code::Page(refs::read_code(&raw)?));
                // The model has now seen this list, so the next action will not
                // repeat it back unchanged.
                self.last_elements.lock().await.insert(
                    context.to_string(),
                    fingerprint(refs::element_content(&raw)?.as_bytes()),
                );
                format!("page:\n{listed}")
            }
            Plan::ScrollTo(reference) => {
                let raw = eval(client, context, &refs::scroll_to(reference)?).await?;
                format!("{reference}: {}", refs::parse_set(&raw)?)
            }
            Plan::FormInput { reference, value } => {
                let set = match secret_exec {
                    Some(sec) => {
                        let template = value.as_str().ok_or_else(|| {
                            anyhow!("active secret handles in `form_input` are only allowed in string `value`")
                        })?;
                        let text = substitute_secret_text(template, sec.resolved);
                        self.edit_text_control_inner(
                            client,
                            context,
                            reference,
                            &text,
                            refs::TextSelection::All,
                            true,
                        )
                        .await?
                        .shown(false)
                    }
                    None => {
                        self.set_form_control(client, context, reference, value, cwd)
                            .await?
                    }
                };
                format!("{reference} is now {set}")
            }
            Plan::FormFill(fields) => {
                let mut done = Vec::new();
                for (reference, value) in fields {
                    let result = match secret_exec {
                        Some(sec)
                            if value
                                .as_str()
                                .is_some_and(|s| !sec.broker.extract_handles_str(s).is_empty()) =>
                        {
                            let template = value.as_str().expect("checked above");
                            let text = substitute_secret_text(template, sec.resolved);
                            self.edit_text_control_inner(
                                client,
                                context,
                                reference,
                                &text,
                                refs::TextSelection::All,
                                true,
                            )
                            .await
                            .map(|edited| edited.shown(false))
                        }
                        _ => {
                            self.set_form_control(client, context, reference, value, cwd)
                                .await
                        }
                    };
                    match result {
                        Ok(set) => done.push(format!("{reference} to {set}")),
                        Err(error) => {
                            let managed = if done.is_empty() {
                                "nothing was set".to_string()
                            } else {
                                format!("set {}", done.join(", "))
                            };
                            bail!("{reference}: {error} — {managed} before that")
                        }
                    }
                }
                format!("set {}", done.join(", "))
            }
            Plan::Drag { x, y, to_x, to_y } => {
                let hit = element_at(client, context, *x, *y).await;
                perform(input::drag(*x, *y, *to_x, *to_y)).await?;
                format!("dragged ({x}, {y}) to ({to_x}, {to_y}){}", landed(&hit))
            }
            Plan::Type { text, reference } => {
                if let Some(sec) = secret_exec {
                    let secret_text = substitute_secret_text(text, sec.resolved);
                    if let Some(reference) = reference {
                        let edited = self
                            .edit_text_control_inner(
                                client,
                                context,
                                reference,
                                &secret_text,
                                refs::TextSelection::End,
                                true,
                            )
                            .await?;
                        let target = &edited.told;
                        let ended = if secret_text.ends_with('\n') || secret_text.ends_with('\r') {
                            ", the last of them Enter — the page may have submitted or cleared it"
                        } else {
                            ""
                        };
                        format!(
                            "typed secret into {target}{ended}; field now reads {}",
                            edited.shown(true)
                        )
                    } else {
                        let (focused_context, focused_ref) = match &sec.focused {
                            Some(pair) => pair.clone(),
                            None => {
                                let (fc, fr) = focused_target(client, context, true).await?;
                                let fr = fr.ok_or_else(|| {
                                    anyhow!("no editable control has focus; no text was sent")
                                })?;
                                (fc, fr)
                            }
                        };
                        let edited = self
                            .edit_text_control_inner(
                                client,
                                &focused_context,
                                &focused_ref,
                                &secret_text,
                                refs::TextSelection::Preserve,
                                true,
                            )
                            .await?;
                        format!(
                            "typed secret into the focused control; field now reads {}",
                            edited.shown(true)
                        )
                    }
                } else if let Some(reference) = reference {
                    let edited = self
                        .edit_text_control(
                            client,
                            context,
                            reference,
                            text,
                            refs::TextSelection::End,
                        )
                        .await?;
                    let target = &edited.told;
                    // A trailing newline was an Enter, and the field the page
                    // just submitted is empty on purpose. Saying so is the
                    // difference between a model reading that as done and
                    // reading it as a field that would not take text.
                    let ended = if text.ends_with('\n') || text.ends_with('\r') {
                        ", the last of them Enter — the page may have submitted or cleared it"
                    } else {
                        ""
                    };
                    format!(
                        "typed {} characters into {target}{ended}; field now reads {}",
                        text.chars().count(),
                        edited.shown(true)
                    )
                } else {
                    let (focused_context, focused_ref) =
                        focused_target(client, context, true).await?;
                    let focused_ref = focused_ref.ok_or_else(|| {
                        anyhow!("no editable control has focus; no text was sent")
                    })?;
                    let edited = self
                        .edit_text_control(
                            client,
                            &focused_context,
                            &focused_ref,
                            text,
                            refs::TextSelection::Preserve,
                        )
                        .await?;
                    format!(
                        "typed {} characters into the focused control; field now reads {}",
                        text.chars().count(),
                        edited.shown(true)
                    )
                }
            }
            Plan::Key { chord, spec } => {
                let (focused_context, _) = focused_target(client, context, false).await?;
                client
                    .call(
                        "input.performActions",
                        json!({ "context": focused_context, "actions": input::press(chord) }),
                    )
                    .await?;
                let target = if focused_context == context {
                    ""
                } else {
                    " in the focused frame"
                };
                format!("pressed {spec}{target}")
            }
            Plan::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                // A wheel goes to whatever is under the pointer, so that is
                // what the outcome is measured on: the page, or the inner
                // scroller or frame under the point — a chat's message list
                // moving is success, not "the page did not move". Over a
                // cross-origin frame that is a different browsing context,
                // and measuring the top document instead describes a page the
                // pointer is not over.
                let at = spot(client, context, *x, *y).await;
                let measured = if at.lost.is_some() {
                    None
                } else {
                    Some(scroll_state(client, &at.context, at.x, at.y).await)
                };
                // A plain page that will not answer is an error, as it always
                // was; a frame that will not is said so in the result.
                let before = match measured {
                    Some(Err(e)) if at.frame.is_none() => return Err(e),
                    Some(m) => m.ok(),
                    None => None,
                };
                // A wheel dispatched to the tab does not reach an
                // out-of-process frame — Firefox drops it, headless or not,
                // and the frame sees no `wheel` event at all. Dispatched to the
                // frame's own context at the translated point, it is a real
                // wheel the frame handles. The tab is the fallback, for a
                // browser that refuses to target a child context.
                let into_frame = match &at.frame {
                    Some(_) => client
                        .call(
                            "input.performActions",
                            json!({
                                "context": at.context,
                                "actions": input::scroll(at.x, at.y, *delta_x, *delta_y),
                            }),
                        )
                        .await
                        .is_ok(),
                    None => false,
                };
                if !into_frame {
                    perform(input::scroll(*x, *y, *delta_x, *delta_y)).await?;
                }
                let outcome = match before {
                    None => format!(
                        "the point is over a cross-origin frame ({}) whose scroll position \
                         could not be read; take a screenshot to see whether it moved",
                        at.lost
                            .as_deref()
                            .or(at.frame.as_deref())
                            .unwrap_or("a frame")
                    ),
                    Some(before) => {
                        scroll_outcome(client, &at, &before, *delta_x, *delta_y).await?
                    }
                };
                format!("scrolled ({delta_x}, {delta_y}) at ({x}, {y}) — {outcome}")
            }
            Plan::Text { main: false } => {
                let mut text = eval(client, context, &refs::page_text()).await?;
                for part in frame_texts(client, context).await {
                    text.push_str("\n\n");
                    text.push_str(&part);
                }
                let text = plain_spaces(text);
                code = Some(Code::Text(text.clone()));
                format!("page text:\n{}", truncate(text, PAGE_TEXT_MAX))
            }
            // The article, not the page around it: no frames, which is where
            // most advertising lives.
            Plan::Text { main: true } => {
                let text = plain_spaces(eval(client, context, &refs::main_text()).await?);
                code = Some(Code::Text(text.clone()));
                format!("main content text:\n{}", truncate(text, PAGE_TEXT_MAX))
            }
            Plan::Eval(script) => {
                let remote = eval_deep(client, context, script)
                    .await
                    .map_err(cyclic_hint)?;
                let result = Evaluated::from_remote(&remote);
                let line = result.line();
                code = Some(Code::Eval(result));
                line
            }
            Plan::SetViewport(w, h) => {
                *self
                    .target_viewport
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = (*w, *h);
                let actual = bidi::Session::on(client.clone(), context.to_string())
                    .set_viewport((*w, *h))
                    .await?;
                self.set_observed_viewport(actual);
                // Viewers map input onto the viewport.
                self.shared.changed();
                // The last screenshot was a different size; comparing against
                // it would only ever say "changed".
                self.last_shot.lock().await.clear();
                if actual == (*w, *h) {
                    format!(
                        "viewport set to {w}x{h}: screenshots and coordinates now use it, for this tab and every tab switched to"
                    )
                } else {
                    format!(
                        "viewport set to {}x{} (requested {w}x{h}; window size constrained by window manager): screenshots and coordinates now use {}x{}",
                        actual.0, actual.1, actual.0, actual.1
                    )
                }
            }
            Plan::Tabs => {
                let tree = client.call("browsingContext.getTree", json!({})).await?;
                self.reconcile_output_caches(&tree).await;
                let mut lines = Vec::new();
                let mut tabs = Vec::new();
                for (at, tab) in tree["contexts"]
                    .as_array()
                    .unwrap_or(&Vec::new())
                    .iter()
                    .enumerate()
                {
                    let id = tab["context"].as_str().unwrap_or_default();
                    let here = if id == context { " (current)" } else { "" };
                    let url = tab["url"].as_str().unwrap_or("about:blank");
                    lines.push(format!("{at}: {url}{here}"));
                    tabs.push(json!({ "index": at, "url": url, "current": id == context }));
                }
                code = Some(Code::Tabs(tabs));
                if lines.is_empty() {
                    "no tabs open".to_string()
                } else {
                    format!("tabs:\n{}", lines.join("\n"))
                }
            }
            Plan::Tab(index) => {
                focus_page(client, context).await?;
                format!("switched to tab {index} for this call; omitted `tab` targets tab 0")
            }
            Plan::Console => {
                let started = client.record_console().await?;
                let lines = client.console(context).await?;
                code = Some(Code::Console(lines.clone()));
                match (started, lines.is_empty()) {
                    (true, true) => CONSOLE_STARTED.to_string(),
                    (true, false) => format!("{CONSOLE_STARTED}\n{}", lines.join("\n")),
                    (false, true) => "console: nothing logged since the last check".to_string(),
                    (false, false) => format!("console:\n{}", lines.join("\n")),
                }
            }
        };
        Ok((happened, code))
    }

    /// Refuse a call whose tab another caller has moved to a different page
    /// since this caller last used it (`docs/specs/browser.md#tabs`). A
    /// navigation takes the tab over and is never refused; neither is a call
    /// without an owner, or an owner's first call on a tab.
    fn check_owner(&self, plan: &Plan, owner: Option<&str>, context: &str) -> Result<()> {
        let Some(owner) = owner else { return Ok(()) };
        if matches!(plan, Plan::Navigate(_) | Plan::Tab(_)) {
            return Ok(());
        }
        let owners = self.owners.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tab) = owners.get(context) else {
            return Ok(());
        };
        match tab.seen.get(owner) {
            Some(seen) if *seen != tab.generation && tab.changed_by != owner => {
                let url = tab.url.as_deref().unwrap_or("another page");
                let by = if tab.changed_by.is_empty() {
                    "a direct browser call".to_string()
                } else {
                    "another script".to_string()
                };
                bail!(
                    "this tab was moved to {url} by {by} since this script last used it, so its page \
                     is not the one this script loaded; nothing was done. Navigate again to take the \
                     tab back, or work in a tab of your own: browser.newTab() (action `new_tab`) \
                     opens one, and its `tab` index scopes every call"
                );
            }
            _ => Ok(()),
        }
    }

    fn record_owner(&self, navigated: bool, owner: Option<&str>, context: &str, url: Option<&str>) {
        let owner = owner.unwrap_or("");
        let mut owners = self.owners.lock().unwrap_or_else(|e| e.into_inner());
        let tab = owners.entry(context.to_string()).or_default();
        if navigated || (tab.url.is_some() && tab.url.as_deref() != url) {
            tab.generation += 1;
            tab.changed_by = owner.to_string();
        }
        tab.url = url.map(str::to_string);
        if tab.seen.len() >= OWNERS_MAX {
            let keep = tab.changed_by.clone();
            tab.seen.retain(|key, _| *key == keep);
        }
        tab.seen.insert(owner.to_string(), tab.generation);
    }

    /// Open a background tab and say its index: the way for concurrent
    /// callers to stop sharing tab 0.
    async fn new_tab(&self, client: &bidi::Client, note: Option<String>) -> Result<Done> {
        let created = client
            .call(
                "browsingContext.create",
                json!({ "type": "tab", "background": true }),
            )
            .await?;
        let id = created["context"]
            .as_str()
            .ok_or_else(|| anyhow!("the browser did not say which tab it opened"))?
            .to_string();
        // The caller asked for this tab; later results need not announce it.
        let _ = client.tabs().await;
        let tree = client.call("browsingContext.getTree", json!({})).await?;
        self.reconcile_output_caches(&tree).await;
        let index = tree["contexts"]
            .as_array()
            .and_then(|tabs| tabs.iter().position(|tab| tab["context"] == id.as_str()))
            .ok_or_else(|| anyhow!("the tab just opened is not in the browser's tab list"))?;
        let mut text =
            format!("opened tab {index} (about:blank); pass `tab: {index}` to act on it");
        let mut value =
            json!({ "result": text, "index": index, "url": "about:blank", "title": null });
        if let Some(note) = note {
            text.push_str(&format!("\n{note}"));
            value["note"] = json!(note);
        }
        Ok(Done::ok(text).with_value(value))
    }

    #[cfg(test)]
    async fn act(&self, args: Args, cwd: &Path) -> Result<Done> {
        let mut resolved_out = None;
        self.act_inner(args, cwd, &mut resolved_out).await
    }

    async fn act_inner(
        &self,
        args: Args,
        cwd: &Path,
        resolved_out: &mut Option<(Arc<SecretBroker>, String, Vec<ResolvedField>)>,
    ) -> Result<Done> {
        let secret_handles = match &self.secrets {
            Some((broker, _)) => extract_secret_handles_from_args(broker, &args)?,
            None => Vec::new(),
        };
        let plan = self.plan(&args)?;

        if secret_handles.is_empty() {
            let _operation = self.operation.lock().await;
            // Checked under the operation lock, which taking control waits for: an
            // action that started first finishes (or outlasts the wait, and is not
            // recorded as the human's), and one that starts later is refused here.
            if let Some(refusal) = self.shared.refusal() {
                bail!("{refusal}");
            }

            // Nothing to start, and starting one to close it would be absurd.
            if let Plan::Close = plan {
                let had = self.live.lock().await.take().is_some();
                *self.pending_died.lock().await = None;
                self.set_observed_viewport(self.target_viewport());
                self.last_shot.lock().await.clear();
                self.last_elements.lock().await.clear();
                if had {
                    self.shared.changed();
                }
                return Ok(Done::ok(if had {
                    "browser closed"
                } else {
                    "no browser was open"
                })
                .with_value(json!({ "closed": had })));
            }

            let (client, previous, note) = self
                .session(
                    args.headless,
                    args.ignore_https_errors,
                    args.fresh_profile,
                    args.persistent,
                )
                .await?;
            if let Plan::NewTab = plan {
                return self.new_tab(&client, note).await;
            }
            let context = if matches!(plan, Plan::Tabs) {
                previous
            } else {
                let index = match &plan {
                    Plan::Tab(index) => *index,
                    _ => args.tab.unwrap_or(0),
                };
                self.tab_context(&client, index).await?
            };
            return self
                .act_with_context(&args, &plan, &client, context, note, cwd, None)
                .await;
        }

        // Two-phase live origin + TLS guard for active secret handles (RFC 0029 §5):
        // Phase 1 inspects the live target control & origin under `self.operation`,
        // releases `self.operation` while awaiting human approval (so live takeover
        // never blocks behind an approval prompt), then Phase 3 re-acquires
        // `self.operation`, re-verifies origin + TLS, and resolves the secret fresh.
        let (broker, agent) = self
            .secrets
            .as_ref()
            .expect("secret handles require configured broker");
        let (origin, tls_verified, note1) = {
            let _operation = self.operation.lock().await;
            if let Some(refusal) = self.shared.refusal() {
                bail!("{refusal}");
            }
            let (client, _previous, note) = self
                .session(
                    args.headless,
                    args.ignore_https_errors,
                    args.fresh_profile,
                    args.persistent,
                )
                .await?;
            let ignore_https_errors = self
                .live
                .lock()
                .await
                .as_ref()
                .is_some_and(|l| l.ignore_https_errors);
            let tls_verified = !ignore_https_errors;
            let index = args.tab.unwrap_or(0);
            let context = self.tab_context(&client, index).await?;
            let origin = self
                .inspect_secret_target_origin(&plan, &client, &context, broker)
                .await?;
            if !tls_verified && origin.starts_with("https://") {
                bail!(
                    "refusing secret injection into HTTPS origin `{origin}` while ignore_https_errors is enabled"
                );
            }
            (origin, tls_verified, note)
        };

        // Phase 2: human approval without holding `self.operation`.
        let authorized = broker
            .authorize(
                agent,
                SecretTarget::Browser {
                    origin: origin.clone(),
                    tls_verified,
                },
                &secret_handles,
            )
            .await?;

        // Phase 3: re-acquire `self.operation`, re-verify refusal, TLS, and live origin.
        let _operation = self.operation.lock().await;
        if let Some(refusal) = self.shared.refusal() {
            bail!("{refusal}");
        }
        let (client, _previous, note2) = self
            .session(
                args.headless,
                args.ignore_https_errors,
                args.fresh_profile,
                args.persistent,
            )
            .await?;
        let ignore_https_errors = self
            .live
            .lock()
            .await
            .as_ref()
            .is_some_and(|l| l.ignore_https_errors);
        let tls_verified = !ignore_https_errors;
        let index = args.tab.unwrap_or(0);
        let context = self.tab_context(&client, index).await?;
        focus_page(&client, &context).await?;
        let focused = self
            .verify_secret_target_origin(&plan, &client, &context, broker, &origin, tls_verified)
            .await?;

        let resolved = broker.resolve_authorized(&authorized).await?;
        *resolved_out = Some((Arc::clone(broker), agent.clone(), resolved.clone()));

        let note = launch_note(note1, note2);
        let sec = SecretExec {
            broker,
            resolved: &resolved,
            focused,
        };
        let done = self
            .act_with_context(&args, &plan, &client, context, note, cwd, Some(&sec))
            .await?;
        Ok(broker
            .inspect_output(agent, "browser", &resolved, done)
            .await)
    }

    async fn inspect_secret_target_origin(
        &self,
        plan: &Plan,
        client: &bidi::Client,
        context: &str,
        broker: &SecretBroker,
    ) -> Result<String> {
        match plan {
            Plan::FormInput { reference, .. }
            | Plan::Type {
                reference: Some(reference),
                ..
            } => {
                let raw = eval(client, context, &refs::secret_target_origin(reference)?).await?;
                let raw_origin = refs::parse_secret_target_origin(&raw)?;
                validate_http_origin(&raw_origin)
            }
            Plan::FormFill(fields) => {
                let mut expected: Option<String> = None;
                for (reference, value) in fields {
                    let Some(s) = value.as_str() else {
                        continue;
                    };
                    if broker.extract_handles_str(s).is_empty() {
                        continue;
                    }
                    let raw =
                        eval(client, context, &refs::secret_target_origin(reference)?).await?;
                    let raw_origin = refs::parse_secret_target_origin(&raw)?;
                    let origin = validate_http_origin(&raw_origin)?;
                    if let Some(prev) = &expected {
                        if *prev != origin {
                            bail!(
                                "refusing `form_fill` across different secret target origins (`{prev}` vs `{origin}`)"
                            );
                        }
                    } else {
                        expected = Some(origin);
                    }
                }
                expected.ok_or_else(|| anyhow!("no secret target found in `form_fill`"))
            }
            Plan::Type {
                reference: None, ..
            } => {
                let (focused_context, focused_ref) = focused_target(client, context, true).await?;
                let _focused_ref = focused_ref
                    .ok_or_else(|| anyhow!("no editable control has focus; no text was sent"))?;
                let raw_origin = eval(client, &focused_context, "window.location.origin").await?;
                validate_http_origin(&raw_origin)
            }
            _ => bail!(
                "active secret handles are only allowed in `form_input`, `form_fill`, and `type`"
            ),
        }
    }

    async fn verify_secret_target_origin(
        &self,
        plan: &Plan,
        client: &bidi::Client,
        context: &str,
        broker: &SecretBroker,
        expected_origin: &str,
        tls_verified: bool,
    ) -> Result<Option<(String, String)>> {
        if !tls_verified && expected_origin.starts_with("https://") {
            bail!(
                "refusing secret injection into HTTPS origin `{expected_origin}` while ignore_https_errors is enabled"
            );
        }
        let check_origin = |raw_origin: &str| -> Result<()> {
            let normalized = raw_origin.trim().to_ascii_lowercase();
            if normalized != expected_origin {
                bail!(
                    "target origin changed from `{expected_origin}` to `{}` while awaiting secret approval; nothing was typed",
                    raw_origin.trim()
                );
            }
            validate_http_origin(&normalized)?;
            Ok(())
        };
        match plan {
            Plan::FormInput { reference, .. }
            | Plan::Type {
                reference: Some(reference),
                ..
            } => {
                let raw = eval(client, context, &refs::secret_target_origin(reference)?).await?;
                let raw_origin = refs::parse_secret_target_origin(&raw)?;
                check_origin(&raw_origin)?;
                Ok(None)
            }
            Plan::FormFill(fields) => {
                for (reference, value) in fields {
                    let Some(s) = value.as_str() else {
                        continue;
                    };
                    if broker.extract_handles_str(s).is_empty() {
                        continue;
                    }
                    let raw =
                        eval(client, context, &refs::secret_target_origin(reference)?).await?;
                    let raw_origin = refs::parse_secret_target_origin(&raw)?;
                    check_origin(&raw_origin)?;
                }
                Ok(None)
            }
            Plan::Type {
                reference: None, ..
            } => {
                let (focused_context, focused_ref) = focused_target(client, context, true).await?;
                let focused_ref = focused_ref
                    .ok_or_else(|| anyhow!("no editable control has focus; no text was sent"))?;
                let raw_origin = eval(client, &focused_context, "window.location.origin").await?;
                check_origin(&raw_origin)?;
                Ok(Some((focused_context, focused_ref)))
            }
            _ => bail!(
                "active secret handles are only allowed in `form_input`, `form_fill`, and `type`"
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn act_with_context(
        &self,
        args: &Args,
        plan: &Plan,
        client: &bidi::Client,
        context: String,
        note: Option<String>,
        cwd: &Path,
        secret_exec: Option<&SecretExec<'_>>,
    ) -> Result<Done> {
        let navigation = matches!(plan, Plan::Navigate(_) | Plan::Reload | Plan::Traverse(_));
        if !matches!(plan, Plan::Tabs) {
            self.check_owner(plan, args.owner.as_deref(), &context)?;
        }
        let requested_wait = args.wait_for.is_some() || args.timeout_ms.is_some();
        let automatic_settle = plan.settles() && !navigation && !requested_wait;
        // Only automatic input settling consumes a pre-action sample. The
        // readiness path owns its own watcher, starting after the action.
        if automatic_settle {
            arm_dom_settle(client, &context).await;
        }
        let budget = args
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(self.config.load_wait);
        let wait_before = requested_wait && plan.waits_before();
        let mut readiness = None;
        if wait_before {
            readiness =
                Some(readiness::wait(client, &context, args.wait_for.as_ref(), budget).await?);
        }
        let started_on = context.clone();
        let (happened, code) = self
            .execute(plan, client, &context, cwd, secret_exec)
            .await?;
        if let Some(Code::Tabs(tabs)) = code {
            // The current tree has already described this session's tabs.
            // Do not retain or replay historical churn after global polling.
            let _ = client.tabs().await?;
            let mut value = json!({ "tabs": tabs });
            let text = match note {
                Some(note) => {
                    value["note"] = json!(note);
                    format!("{happened}\n{note}")
                }
                None => happened,
            };
            return Ok(Done::ok(text).with_value(value));
        }

        if navigation || (requested_wait && !wait_before) {
            readiness =
                Some(readiness::wait(client, &context, args.wait_for.as_ref(), budget).await?);
        } else if automatic_settle {
            // If the action started a page load, wait for the new document before
            // asking whether its DOM is stable. Navigation wipes the pre-action
            // watcher; settle_dom notices that and arms the replacement page.
            settle_navigation(client, &context, self.config.load_wait).await;
            settle_dom(client, &context).await;
        }

        // What code receives (`docs/specs/browser.md#what-code-receives`):
        // the action's own part, then where the tab is and what happened on
        // the way, as fields rather than the lines below.
        let bounded = matches!(code, Some(Code::Eval(_) | Code::Text(_)));
        let mut value = match code {
            Some(Code::Eval(result)) => result.code(),
            Some(Code::Text(text)) => text_code(text),
            Some(Code::Page(page)) => page,
            Some(Code::Console(entries)) => json!({ "entries": entries }),
            Some(Code::Tabs(_)) => unreachable!("answered above"),
            None => json!({ "result": happened }),
        };
        // The action's bounded truncation diagnostic is independent of launch notes.
        let cut_note = value["note"].as_str().map(str::to_owned);
        let finish = |value| {
            if bounded {
                bound_eval_text_result(value, cut_note.as_deref())
            } else {
                value
            }
        };
        let mut text = happened;
        if let Some(readiness) = &readiness {
            text.push_str(&format!("\n{readiness}"));
            value["readiness"] = readiness.code();
        }
        if let Some(note) = note {
            text.push_str(&format!("\n{note}"));
            value["note"] = json!(match value["note"].as_str() {
                Some(cut) => format!("{cut}\n{note}"),
                None => note,
            });
        }

        // A click can open a tab, and nothing about the screenshot that follows
        // would say so. A model that does not know keeps driving the page
        // underneath.
        let mut opened = Vec::new();
        let mut closed = 0;
        for change in client.tabs().await.unwrap_or_default() {
            if let bidi::TabChange::Closed { context } = &change {
                self.last_shot.lock().await.remove(context);
                self.last_elements.lock().await.remove(context);
                self.owners
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(context);
            }
            match change {
                // The tab being driven is not a new tab, whatever order the
                // events arrived in.
                bidi::TabChange::Opened { context: same, .. } if same == context => {}
                bidi::TabChange::Opened { url, .. } => {
                    let url = if url.is_empty() {
                        "about:blank".to_string()
                    } else {
                        url
                    };
                    text.push_str(&format!(
                        "\na new tab opened: {url} — `tabs` lists them; target it with `tab`: index"
                    ));
                    opened.push(url);
                }
                bidi::TabChange::Closed { context: gone } if gone == started_on => {
                    text.push_str("\nthe tab being driven was closed");
                    value["tab_closed"] = json!(true);
                    closed += 1;
                }
                bidi::TabChange::Closed { .. } => {
                    text.push_str("\na tab closed");
                    closed += 1;
                }
            }
        }
        if !opened.is_empty() {
            value["opened_tabs"] = json!(opened);
        }
        if closed > 0 {
            value["closed_tabs"] = json!(closed);
        }

        let place = location(client, &context).await;
        self.record_owner(
            navigation || matches!(plan, Plan::Tab(_)),
            args.owner.as_deref(),
            &context,
            place.as_ref().map(|(url, _)| url.as_str()),
        );
        value["url"] = json!(place.as_ref().map(|(url, _)| url));
        value["title"] = json!(place.as_ref().map(|(_, title)| title));
        if let Some((url, title)) = &place {
            text.push_str(&format!("\nurl: {url}"));
            if !title.is_empty() {
                text.push_str(&format!("\ntitle: {title}"));
            }
            // A site-side login refusal is useful context, not a reason to
            // fail the action, retry credentials or alter the browser session.
            if signin::google_rejection(url)
                && let Ok(page) = eval(client, &context, &refs::page_text()).await
                && signin::unsupported_browser(&page)
            {
                text.push('\n');
                text.push_str(signin::GOOGLE_NOTE);
            }
        }

        // Fresh refs, so the next call does not have to spend a round trip
        // asking for them — which is what would otherwise make refs *slower*
        // than the coordinates they replace. A list is ~1/5 of a screenshot in
        // tokens, and only sent when it changed. Code keeps no copy of the
        // last one, so it gets the list every time.
        if plan.photographs()
            && let Ok(raw) = eval(
                client,
                &context,
                &refs::read_page(refs::Scope::Page, refs::MAX_TAGGING_ALONG),
            )
            .await
            && let Ok(listed) = refs::parse_read(&raw, refs::Scope::Page)
            && let Ok(content) = refs::element_content(&raw)
        {
            if let Ok((lines, more)) = refs::listed_lines(&raw) {
                value["elements"] = json!(lines);
                if more > 0 {
                    value["more_elements"] = json!(more);
                }
            }
            let print = fingerprint(content.as_bytes());
            let mut last = self.last_elements.lock().await;
            if last.get(&context) != Some(&print) {
                last.insert(context.clone(), print);
                text.push_str(&format!("\nelements:\n{listed}"));
            }
        }

        if !args.screenshot.unwrap_or(plan.photographs()) {
            return Ok(Done::ok(text).with_value(finish(value)));
        }

        // Explicitly asked for, rather than implied by the action.
        let forced = args.screenshot == Some(true) || matches!(plan, Plan::Screenshot);
        match self.capture(client, &context, forced).await {
            Ok(Shot::Fresh {
                image,
                path,
                width,
                height,
            }) => {
                text.push_str(&format!(
                    "\nscreenshot: {} ({width}x{height})",
                    path.display()
                ));
                value["screenshot"] = json!({ "path": path, "width": width, "height": height });
                Ok(Done::ok(text)
                    .with_images(vec![image])
                    .with_value(finish(value)))
            }
            Ok(Shot::Unchanged { at }) => {
                text.push_str(&format!(
                    "\nscreenshot: unchanged, pixel for pixel, from the last one ({})",
                    at.display()
                ));
                value["screenshot"] = json!({ "path": at, "unchanged": true });
                Ok(Done::ok(text).with_value(finish(value)))
            }
            // The screenshot was the whole request, so failing it is failing.
            Err(e) if matches!(plan, Plan::Screenshot) => Err(e),
            // Everything else already happened. Reporting a failed *click*
            // because the picture of it failed invites the model to click
            // again, and the second click is not a retry — it is a second
            // click.
            Err(e) => {
                text.push_str(&format!("\nscreenshot failed: {e:#}"));
                value["screenshot"] = json!({ "error": format!("{e:#}") });
                Ok(Done::ok(text).with_value(finish(value)))
            }
        }
    }

    /// Photograph the viewport, keep a copy on disk, hand the bytes to the
    /// model.
    ///
    /// The disk copy is not redundant: the image itself never reaches the
    /// session log, so the path is what a human has afterwards, and what the
    /// text of the result can point at.
    async fn capture(&self, client: &bidi::Client, context: &str, forced: bool) -> Result<Shot> {
        let result = client
            .call(
                "browsingContext.captureScreenshot",
                json!({
                    "context": context,
                    "origin": "viewport",
                    "format": { "type": "image/png" },
                }),
            )
            .await?;
        let data = result["data"]
            .as_str()
            .ok_or_else(|| anyhow!("the browser returned a screenshot with no data"))?
            .to_string();

        // An action that changed nothing produces the same pixels, and sending
        // them again costs an image in the context window to say "as you were".
        // Saying so in words is cheaper *and* more informative — but only when
        // the screenshot was implied. A model that asked for one is owed one,
        // because the earlier copy may be long out of its context by now.
        let fingerprint = fingerprint(data.as_bytes());
        let mut last = self.last_shot.lock().await;
        if !forced
            && let Some((seen, at)) = last.get(context)
            && *seen == fingerprint
        {
            return Ok(Shot::Unchanged { at: at.clone() });
        }

        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&data)
            .context("the browser's screenshot was not valid base64")?;
        let (width, height) = png_size(&bytes).unwrap_or(self.current_viewport());

        let path = self.shot_path();
        // A failed write loses the human's copy, not the model's: the image is
        // already in hand, so say so and carry on.
        let path = match bruh_core::write_private_shot(&path, &bytes) {
            Ok(()) => path,
            Err(e) => PathBuf::from(format!("<not saved: {e}>")),
        };

        last.insert(context.to_string(), (fingerprint, path.clone()));
        Ok(Shot::Fresh {
            image: Image {
                media_type: "image/png".into(),
                data,
            },
            path,
            width,
            height,
        })
    }

    fn shot_path(&self) -> PathBuf {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let n = SHOT_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        self.config.shots.join(format!("{secs}-{pid}-{n}.png"))
    }
}

/// What a pointer action is aimed at.
///
/// A ref is exact and survives a re-layout; a point is what is left when the
/// DOM cannot be trusted — a canvas, a transform, a frame we may not read. Both
/// end up as a real click at a real coordinate, because that is what the page
/// experiences.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Ref(String),
    Point { x: i64, y: i64 },
}

/// A resolved call: every argument checked, nothing started yet.
#[derive(Debug)]
enum Plan {
    Navigate(String),
    /// Negative goes back, positive forward.
    Traverse(i64),
    Reload,
    Screenshot,
    Click {
        at: Target,
        button: u8,
        count: u32,
        /// What to call it, decided where the button name still exists.
        verb: String,
    },
    Move {
        at: Target,
    },
    Drag {
        x: i64,
        y: i64,
        to_x: i64,
        to_y: i64,
    },
    ReadPage(refs::Read),
    ScrollTo(String),
    FormInput {
        reference: String,
        value: Value,
    },
    /// Several fields in one call, because one field per call is one model
    /// round trip per field.
    FormFill(Vec<(String, Value)>),
    Type {
        text: String,
        reference: Option<String>,
    },
    Key {
        chord: keys::Chord,
        spec: String,
    },
    Scroll {
        x: i64,
        y: i64,
        delta_x: i64,
        delta_y: i64,
    },
    /// `main`: the main content only, without navigation, consent
    /// dialogs, advertising or other page furniture.
    Text {
        main: bool,
    },
    Eval(String),
    Console,
    Tabs,
    /// Open a tab of its own for a caller working alongside others.
    NewTab,
    Tab(usize),
    /// Re-pin the coordinate space for this and every later tab.
    SetViewport(u32, u32),
    Close,
}

impl Plan {
    /// Reads observe their requested condition before producing data. Eval is
    /// deliberately post-action: arbitrary JavaScript can mutate the page.
    /// This classification is independent of automatic screenshot settling.
    fn waits_before(&self) -> bool {
        matches!(
            self,
            Plan::Text { .. } | Plan::ReadPage(_) | Plan::Console | Plan::Screenshot
        )
    }

    /// Whether the answer is a picture by default. Anything that changes the
    /// page is photographed; anything that only reads is not.
    fn photographs(&self) -> bool {
        !matches!(
            self,
            Plan::Text { .. }
                | Plan::Eval(_)
                | Plan::Console
                | Plan::Tabs
                | Plan::NewTab
                | Plan::Close
                // A read is the alternative to looking, not an addition to it.
                | Plan::ReadPage(_)
        )
    }

    /// Whether meaningful page state must settle before it is photographed.
    fn settles(&self) -> bool {
        matches!(
            self,
            Plan::Click { .. }
                | Plan::Move { .. }
                | Plan::Drag { .. }
                | Plan::Type { .. }
                | Plan::Key { .. }
                | Plan::Scroll { .. }
                | Plan::FormInput { .. }
                | Plan::FormFill(_)
                | Plan::ScrollTo(_)
                // Not because switching loads anything, but because the tab
                // switched to may still be loading — a tab a link opened a
                // moment ago usually is.
                | Plan::Tab(_)
        )
    }
}

/// Where an action landed, and how to say so.
struct Aim {
    x: i64,
    y: i64,
    told: String,
    /// The target is an `<input type=file>`.
    file: bool,
}

enum Shot {
    Fresh {
        image: Image,
        path: PathBuf,
        width: u32,
        height: u32,
    },
    /// Pixel-for-pixel what the model was last shown.
    Unchanged { at: PathBuf },
}

/// A cheap hash — FNV-1a — of the screenshot as it goes to the model.
///
/// Not a checksum anyone else has to agree with: it exists only to answer "are
/// these the same pixels as last time", and a collision costs one skipped
/// screenshot rather than a wrong answer.
fn fingerprint(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

impl Browser {
    pub fn definition(&self) -> ToolDef {
        let (w, h) = self.current_viewport();
        ToolDef {
            name: "browser".into(),
            description: format!(
                "Drive a real Firefox: look at a page, click, type, scroll, read its text, run JS.\n\n\
                 **Prefer refs to coordinates.** `read_page` lists what can be acted on, named \
                 as a screen reader would name it, with what a field holds after `=`: \
                 `button \"Save\" [ref_abcd_12]`, `textbox \"Search\" [ref_abcd_3] = \"shoes\"`, \
                 `checkbox \"Remember me\" [ref_abcd_4] (checked)`, `button \"Continue\" [ref_abcd_5] (disabled)`. \
                 It sees into web components and same-origin frames. Then \
                 {{\"action\": \"click\", \"ref\": \"ref_abcd_12\"}} — copy the entire issued ref, including its page namespace. It survives a \
                 re-layout that would move a coordinate. Any action that changes the page comes \
                 back with a fresh `elements:` list when that list changed, so you rarely need to \
                 call `read_page` again; no list means it is the same one you last saw. A ref that \
                 something covers is refused, naming what covers it.\n\n\
                 Coordinates remain for what the DOM cannot address — a canvas, a transformed \
                 element, a cross-origin frame: {{\"action\": \"click\", \"x\": 640, \"y\": 380}}. \
                 They are CSS pixels in the viewport, origin top-left, and every screenshot is \
                 exactly the viewport — {w}x{h} unless `set_viewport` changed it, the same \
                 space — so click what you see. Every pointer action \
                 reports what it actually landed on.\n\n\
                 Actions that change the page return a screenshot, unless it is pixel-for-pixel \
                 the one you already have; pass \"screenshot\": false to skip it or true to force \
                 one for tab-scoped actions. `tabs` rejects screenshot: true; request a separate \
                 screenshot with a tab index instead. The window stays open between calls, so a login or a dismissed banner still \
                 holds. On the first action, optional `headless`: true runs without a window and \
                 false shows one; omit it for the configured default. The mode lasts until close.\n\
                 `ignore_https_errors`: true is opt-in and only for a site whose certificate\n\
                 is known to be broken; it also must be set on the first action and lasts until close.\n\
                 `fresh_profile`: true on the first action uses an empty temporary profile with no imported\n\
cookies or logins, useful for local widget previews. It never reads or changes the configured\n\
profile or its personal source. persistent: true on the first action keeps one profile across\n\
launches instead of a throwaway clone — cookies, site data and history accumulate, as in a\n\
browser a person uses; seeded from the configured profile once, then left alone. Omit it for\n\
the normal configured profile; call close before changing this choice.\n\
                 cookies or logins, useful for local widget previews. It never reads or changes the configured\n\
                 profile or its personal source. Omit it for the normal configured profile; call close before\n\
                 changing this choice. A crash relaunch retains it; deliberate close resets it.\n\n\
                 Navigation reports readiness: ready, empty, loading, or redirecting and timed_out.\n\
                 Optional wait_for: {{text: \"literal text\"}} or {{selector: \"CSS\"}} waits for\n\
                 visible content and DOM quiet (before reads; after eval, resize, and input); on a page\n\
                 that keeps changing, a condition matched for 1.5s is ready (`dom: still changing`). timeout_ms bounds\n\
                 readiness observation to 0–30000 ms (default 8000), not total call time;\n\
                 navigation's initial DOMContentLoaded protocol wait is separately capped at 60s.\n\
                 Automatic readiness is best-effort; use wait_for for app-specific readiness. No network-idle wait.\n\
                 Text uses native rendered subtrees; bare text at shadow/visibility cuts has limited\n\
                 CSS whitespace/casing fallback. Prefer selector conditions for exact readiness there.\n\n\
                 Actions and the arguments they need:\n\
                 - navigate: url\n\
                 - back: nothing\n\
                 - forward: nothing\n\
                 - reload: nothing\n\
                 - screenshot: nothing\n\
                 - read_page: optional filter = page (default), viewport or focused (nearest\n\
                   dialog, form or landmark around focus); root_ref reads an element's subtree.\n\
                   max_items = 1–200 (default 200). If next_cursor is returned, continue with\n\
                   cursor and optionally max_items, without filter/root_ref. Cursors retain\n\
                   snapshot order and refs; a changed page needs a fresh read without cursor.\n\
                 - click: ref, or x and y (optional button = left|middle|right, count for a double click)\n\
                 - move: ref, or x and y (hover)\n\
                 - scroll_to: ref\n\
                 - form_input: ref, value — replaces a text field or contenteditable with real\n\
                   keyboard input and verifies it stuck, or sets a checkbox, radio or <select>;\n\
                   the way to use a native\n\
                   <select>, whose option list is drawn where no click can reach it.\n\
                   A \\n in the value is a line break, never a submit — use this, not `type`,\n\
                   for multi-line text in a chat box or prompt field. Also the only way into\n\
                   a file input (value = a path, or a list of paths; a click would open a native\n\
                   dialog) and a date/time/range/color picker (value in the input's own format,\n\
                   e.g. 2024-03-15 or #ff0000)\n\
                 - form_fill: fields = [{{\"ref\": ..., \"value\": ...}}, ...] — a whole form in\n\
                   one call. Prefer this over one form_input per field: a login is one call,\n\
                   not three. It stops at the first field it cannot set and says what it managed\n\
                 - drag: x, y, to_x, to_y\n\
                 - type: text, optional ref — focuses, types and verifies in one action when ref\n\
                   is given; otherwise types into whatever has focus; \\n presses Enter, which\n\
                   submits — for a line break inside a field use form_input\n\
                 - key: keys, one chord — \"Enter\", \"Tab\", \"ctrl+l\", \"shift+Tab\"\n\
                 - scroll: delta_y (positive scrolls down), optional delta_x, x, y — moves\n\
                   whatever scrolls under that point (the page by default, an inner list, or a\n\
                   frame, cross-origin ones included), and reports what moved and where it now is\n\
                 - text: the page as plain text, no screenshot — including cross-origin frames,\n\
                   each under `[in frame <origin>]`; no-break spaces come back as plain spaces;\n\
                   filter = \"main\": the main content only\n\
                 - eval: script, a JavaScript expression evaluated in the page; promises are awaited\n\
                   and the result is plain JSON (return the object, no JSON.stringify needed).\n\
                   In a script, await browser.eval(() => ..., arg) resolves to the value itself,\n\
                   unshortened up to 512 KiB as JSON; tools.describe('browser') has the script API\n\
                 - console: this tab's console output since its last check. Recording starts\n\
                   at the first check: a recording browser reads every value a page logs,\n\
                   which pages can detect\n\
                 - tabs: list the open tabs (session-wide)\n\
                 - new_tab: open a background tab and say its index\n\
                 - tab: index — activate and inspect one tab for this call\n\
                 - set_viewport: viewport = WIDTHxHEIGHT, e.g. 1920x1080 — resize the page to a\n\
                   size users have, for this and every later tab; later screenshots and\n\
                   coordinates use it. Bigger screenshots cost more tokens\n\
                 - close: shut the browser down\n\n\
                 Clicking can open a tab; when it does, the result says so and \
                 `tabs` lists them. Every tab-scoped action accepts optional `tab`: index, \
                 defaulting to 0 on every call, not the last selected tab. `tabs` and `close` \
                 are session-wide. Legacy action `tab` uses `index` for that call only. \
                 Refs belong to the document that issued them; never reuse one in another tab."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "navigate", "back", "forward", "reload", "screenshot",
                            "click", "move", "drag", "type", "key", "scroll",
                            "text", "read_page", "scroll_to", "form_input", "form_fill",
                            "eval", "console", "tabs", "new_tab", "tab", "set_viewport", "close"
                        ],
                        "description": "What to do."
                    },
                    "url": { "type": "string", "description": "For navigate. A bare host gets https://." },
                    "wait_for": {
                        "type": "object",
                        "description": "Wait for exactly one nonempty condition: a visible text literal, a visible CSS selector in the top document including open shadow roots, or js, an expression truthy in the page (its globals; throwing means not yet) — plus DOM quiet, or, while the page keeps changing, the condition matching for 1.5s. Use it instead of sleeping. Text uses native rendered subtrees; bare text at shadow/visibility cuts has limited CSS whitespace/casing fallback, so prefer selectors for exact readiness there. Before reads; after eval, resize, and mutations. Timeout is reported, not hidden.",
                        "properties": {
                            "text": { "type": "string", "minLength": 1 },
                            "selector": { "type": "string", "minLength": 1 },
                            "js": { "type": "string", "minLength": 1 }
                        },
                        "additionalProperties": false
                    },
                    "timeout_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "description": "Readiness observation budget in milliseconds, default 8000; not a total call deadline. Navigation/reload first wait for DOMContentLoaded with a separate 60s protocol cap. A readiness timeout preserves the page and reports loading/redirecting." },
                    "x": { "type": "integer", "description": "Viewport x, in CSS pixels from the left." },
                    "y": { "type": "integer", "description": "Viewport y, in CSS pixels from the top." },
                    "to_x": { "type": "integer", "description": "For drag: where to release." },
                    "to_y": { "type": "integer", "description": "For drag: where to release." },
                    "text": { "type": "string", "description": "For type: the text to type." },
                    "keys": { "type": "string", "description": "For key: one chord, e.g. Enter or ctrl+l." },
                    "button": { "type": "string", "enum": ["left", "middle", "right"], "description": "For click. Default left." },
                    "count": { "type": "integer", "description": "For click: 2 for a double click. Default 1." },
                    "delta_x": { "type": "integer", "description": "For scroll: horizontal, positive is right." },
                    "delta_y": { "type": "integer", "description": "For scroll: vertical, positive is down." },
                    "script": { "type": "string", "description": "For eval: a JavaScript expression." },
                    "index": { "type": "integer", "minimum": 0, "description": "For legacy action tab: which tab to activate and inspect for this call, as listed by `tabs`." },
                    "tab": { "type": "integer", "minimum": 0, "description": "Tab index for any tab-scoped action; defaults to 0 on every call. tabs and close are session-wide. Legacy action tab uses index instead." },
                    "owner": { "type": "string", "description": "Set by the script SDK per script run: refuses a call whose tab another caller moved since." },
                    "viewport": { "type": "string", "description": "For set_viewport: WIDTHxHEIGHT in CSS pixels, e.g. 1920x1080." },
                    "ref": { "type": "string", "description": "An opaque element ref from read_page, e.g. ref_abcd_12. Copy the entire issued ref including its page namespace. Preferred over x/y; type can use it to focus, type and verify in one action." },
                    "filter": { "type": "string", "enum": ["page", "viewport", "focused", "main"], "description": "For read_page. Default page: everything interactive; focused: nearest dialog, form or landmark around focus. For text: main is the main content only." },
                    "root_ref": { "type": "string", "description": "For read_page: read this element and descendants instead of the whole page. Not combined with focused or cursor." },
                    "cursor": { "type": "string", "description": "For read_page: next_cursor from the preceding snapshot page. Continue without filter/root_ref; stale cursors require a fresh read." },
                    "max_items": { "type": "integer", "minimum": 1, "maximum": 200, "description": "For read_page: items per page, default 200." },
                    "value": { "anyOf": [{ "type": "string" }, { "type": "number" }, { "type": "boolean" }, { "type": "array", "items": { "type": "string" } }], "description": "For form_input: what to set. A boolean ticks or clears a checkbox; a path or list of paths fills a file input." },
                    "fields": {
                        "type": "array",
                        "description": "For form_fill: every field of a form in one call.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "ref": { "type": "string" },
                                "value": { "anyOf": [{ "type": "string" }, { "type": "number" }, { "type": "boolean" }, { "type": "array", "items": { "type": "string" } }] }
                            },
                            "required": ["ref", "value"],
                            "additionalProperties": false
                        }
                    },
                    "screenshot": { "type": "boolean", "description": "Override whether a tab-scoped result carries a screenshot. tabs rejects true; request action screenshot with a tab index instead." },
                    "headless": { "type": "boolean", "description": "When starting Firefox: true for no window, false for a visible one. Omit to use the configured default. Call close before changing a running browser's mode." },
                    "ignore_https_errors": { "type": "boolean", "description": "Opt in to ignore invalid HTTPS certificates for this browser session. Must be set on the first action; call close before changing it." },
                    "fresh_profile": { "type": "boolean", "description": "On the first action, true starts an empty owner-only temporary profile with no imported cookies/logins, without reading or maintaining the configured profile or its personal source. Default false. Call close before changing it; crash relaunch retains the choice and deliberate close resets it." },
                    "persistent": { "type": "boolean", "description": "On the first action, true keeps one dedicated profile across launches (seeded once from the configured profile): cookies, site data and history accumulate, as in a browser a person uses. Default false. Call close before changing it." }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
            // The result is the point: a click whose screenshot arrives later is
            // a click the model cannot check. And a browser is one shared thing,
            // so two calls at once would fight over the pointer.
            asyncness: Async::Never,
            concurrency: Concurrency::Exclusive,
        }
    }
}

#[async_trait::async_trait]
impl Tool for Browser {
    fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
        let mut forked = self.fork();
        if let Some((broker, _)) = &forked.secrets {
            forked.secrets = Some((Arc::clone(broker), agent.to_string()));
        }
        let child = Arc::new(forked);
        if let Some(catalog) = &self.catalog {
            catalog.register(agent, &child);
        }
        Some(child)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOut {
        if let Some((broker, _)) = &self.secrets
            && !broker.extract_handles(&args).is_empty()
            && let Err(e) = validate_secret_raw_args(broker, &args)
        {
            return ToolOut::err(bruh_core::diagnostics::model_error(&e));
        }
        let args: Args = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolOut::err(format!("bad arguments: {e}")),
        };
        let mut resolved_out = None;
        match self.act_inner(args, &ctx.cwd, &mut resolved_out).await {
            Ok(done) => ToolOut::Done(done),
            // `:#` so the context chain comes with it: "connecting to ws://…:
            // connection refused" beats either half alone.
            Err(e) => {
                let done = Done::err(bruh_core::diagnostics::model_error(&e));
                let done = match resolved_out {
                    Some((broker, agent, resolved)) => {
                        broker
                            .inspect_output(&agent, "browser", &resolved, done)
                            .await
                    }
                    None => done,
                };
                ToolOut::Done(done)
            }
        }
    }
}

struct SecretExec<'a> {
    broker: &'a SecretBroker,
    resolved: &'a [ResolvedField],
    focused: Option<(String, String)>,
}

fn validate_secret_raw_args(broker: &SecretBroker, raw_args: &Value) -> Result<()> {
    let Some(obj) = raw_args.as_object() else {
        bail!(
            "active secret handles are only allowed in `form_input`, `form_fill`, and `type` values/text"
        );
    };
    let action = obj.get("action").and_then(Value::as_str).unwrap_or("");
    if !matches!(action, "form_input" | "form_fill" | "type") {
        bail!(
            "active secret handles are only allowed in `form_input`, `form_fill`, and `type` values/text, not in `{action}`"
        );
    }
    for (k, v) in obj {
        if !broker.extract_handles_str(k).is_empty() {
            bail!("active secret handle in argument key `{k}` is not allowed");
        }
        match (action, k.as_str()) {
            ("form_input", "value") => {
                if !broker.extract_handles(v).is_empty() && !v.is_string() {
                    bail!(
                        "active secret handles in `form_input` are only allowed in string `value`"
                    );
                }
            }
            ("form_fill", "fields") => {
                if !broker.extract_handles(v).is_empty() {
                    let Some(items) = v.as_array() else {
                        bail!(
                            "active secret handles in `form_fill` are only allowed in `fields[].value` strings"
                        );
                    };
                    for (idx, item) in items.iter().enumerate() {
                        if !broker.extract_handles(item).is_empty() {
                            let Some(fobj) = item.as_object() else {
                                bail!(
                                    "active secret handles in `form_fill` are only allowed in `fields[{idx}].value` strings"
                                );
                            };
                            for (fk, fv) in fobj {
                                if !broker.extract_handles_str(fk).is_empty() {
                                    bail!(
                                        "active secret handle in `fields[{idx}]` key is not allowed"
                                    );
                                }
                                if fk == "value" {
                                    if !broker.extract_handles(fv).is_empty() && !fv.is_string() {
                                        bail!(
                                            "active secret handles in `form_fill` are only allowed in string `fields[{idx}].value`"
                                        );
                                    }
                                } else if !broker.extract_handles(fv).is_empty() {
                                    bail!(
                                        "active secret handle in `fields[{idx}].{fk}` is not allowed; active secret handles are only allowed in `fields[].value`"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            ("type", "text") => {
                if !broker.extract_handles(v).is_empty() && !v.is_string() {
                    bail!("active secret handles in `type` are only allowed in string `text`");
                }
            }
            _ => {
                if !broker.extract_handles(v).is_empty() {
                    bail!(
                        "active secret handle in `{k}` is not allowed; active secret handles are only allowed in `form_input` `value`, `form_fill` `fields[].value`, or `type` `text`"
                    );
                }
            }
        }
    }
    Ok(())
}

fn extract_secret_handles_from_args(broker: &SecretBroker, args: &Args) -> Result<Vec<String>> {
    for (name, opt) in [
        ("url", args.url.as_deref()),
        ("keys", args.keys.as_deref()),
        ("button", args.button.as_deref()),
        ("script", args.script.as_deref()),
        ("ref", args.reference.as_deref()),
        ("filter", args.filter.as_deref()),
        ("root_ref", args.root_ref.as_deref()),
        ("cursor", args.cursor.as_deref()),
        ("viewport", args.viewport.as_deref()),
    ] {
        if opt.is_some_and(|s| !broker.extract_handles_str(s).is_empty()) {
            bail!(
                "active secret handle in `{name}` is not allowed; active secret handles are only allowed in `form_input` `value`, `form_fill` `fields[].value`, or `type` `text`"
            );
        }
    }
    if args.wait_for.as_ref().is_some_and(|w| w.has_handle(broker)) {
        bail!(
            "active secret handle in `wait_for` is not allowed; active secret handles are only allowed in `form_input` `value`, `form_fill` `fields[].value`, or `type` `text`"
        );
    }

    let mut handles = Vec::new();
    match args.action {
        Action::FormInput => {
            if args
                .text
                .as_deref()
                .is_some_and(|s| !broker.extract_handles_str(s).is_empty())
            {
                bail!("active secret handle in `text` is not allowed for `form_input`");
            }
            if let Some(fields) = &args.fields
                && fields.iter().any(|f| {
                    !broker.extract_handles_str(&f.reference).is_empty()
                        || !broker.extract_handles(&f.value).is_empty()
                })
            {
                bail!("active secret handle in `fields` is not allowed for `form_input`");
            }
            if let Some(value) = &args.value
                && !broker.extract_handles(value).is_empty()
            {
                let Some(s) = value.as_str() else {
                    bail!(
                        "active secret handles in `form_input` are only allowed in string `value`"
                    );
                };
                handles.extend(broker.extract_handles_str(s));
            }
        }
        Action::FormFill => {
            if args
                .text
                .as_deref()
                .is_some_and(|s| !broker.extract_handles_str(s).is_empty())
            {
                bail!("active secret handle in `text` is not allowed for `form_fill`");
            }
            if args
                .value
                .as_ref()
                .is_some_and(|v| !broker.extract_handles(v).is_empty())
            {
                bail!("active secret handle in `value` is not allowed for `form_fill`");
            }
            if let Some(fields) = &args.fields {
                for (idx, field) in fields.iter().enumerate() {
                    if !broker.extract_handles_str(&field.reference).is_empty() {
                        bail!(
                            "active secret handle in `fields[{idx}].ref` is not allowed; active secret handles are only allowed in `fields[].value`"
                        );
                    }
                    if !broker.extract_handles(&field.value).is_empty() {
                        let Some(s) = field.value.as_str() else {
                            bail!(
                                "active secret handles in `form_fill` are only allowed in string `fields[{idx}].value`"
                            );
                        };
                        for h in broker.extract_handles_str(s) {
                            if !handles.contains(&h) {
                                handles.push(h);
                            }
                        }
                    }
                }
            }
        }
        Action::Type => {
            if args
                .value
                .as_ref()
                .is_some_and(|v| !broker.extract_handles(v).is_empty())
            {
                bail!("active secret handle in `value` is not allowed for `type`");
            }
            if let Some(fields) = &args.fields
                && fields.iter().any(|f| {
                    !broker.extract_handles_str(&f.reference).is_empty()
                        || !broker.extract_handles(&f.value).is_empty()
                })
            {
                bail!("active secret handle in `fields` is not allowed for `type`");
            }
            if let Some(text) = &args.text {
                handles.extend(broker.extract_handles_str(text));
            }
        }
        _ => {
            let has_any = args
                .text
                .as_deref()
                .is_some_and(|s| !broker.extract_handles_str(s).is_empty())
                || args
                    .value
                    .as_ref()
                    .is_some_and(|v| !broker.extract_handles(v).is_empty())
                || args.fields.as_ref().is_some_and(|fields| {
                    fields.iter().any(|f| {
                        !broker.extract_handles_str(&f.reference).is_empty()
                            || !broker.extract_handles(&f.value).is_empty()
                    })
                });
            if has_any {
                bail!(
                    "active secret handles are only allowed in `form_input`, `form_fill`, and `type` values/text"
                );
            }
        }
    }
    Ok(handles)
}

fn validate_http_origin(raw: &str) -> Result<String> {
    let origin = raw.trim();
    if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
        bail!(
            "refusing secret injection into opaque or empty origin `{origin}` — secrets can only be injected into http:// or https:// origins"
        );
    }
    let lower = origin.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .ok_or_else(|| {
            anyhow!(
                "refusing secret injection into non-HTTP(S) origin `{origin}` — secrets can only be injected into http:// or https:// origins"
            )
        })?;
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', ' ', '\t', '\r', '\n']) {
        bail!("refusing secret injection into invalid origin `{origin}`");
    }
    let port_part = if let Some(after_bracket) = rest.strip_prefix('[') {
        let Some((_, after)) = after_bracket.split_once(']') else {
            bail!("refusing secret injection into invalid origin `{origin}`");
        };
        if !after.is_empty() {
            after.strip_prefix(':').ok_or_else(|| {
                anyhow!("refusing secret injection into invalid origin `{origin}`")
            })?
        } else {
            ""
        }
    } else if let Some((host, port)) = rest.split_once(':') {
        if host.is_empty() {
            bail!("refusing secret injection into invalid origin `{origin}`");
        }
        port
    } else {
        ""
    };
    if !port_part.is_empty() && port_part.parse::<u16>().is_err() {
        bail!("refusing secret injection into invalid origin `{origin}`");
    }
    Ok(lower)
}

fn substitute_secret_text(template: &str, resolved: &[ResolvedField]) -> Zeroizing<String> {
    if let Some(exact) = resolved.iter().find(|r| r.handle == template) {
        return exact.value.clone();
    }
    let mut out = Zeroizing::new(template.to_string());
    for field in resolved {
        if out.contains(&field.handle) {
            out = Zeroizing::new(out.replace(&field.handle, field.value.as_str()));
        }
    }
    out
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Action {
    Navigate,
    Back,
    Forward,
    Reload,
    Screenshot,
    Click,
    Move,
    Drag,
    Type,
    Key,
    Scroll,
    Text,
    ReadPage,
    ScrollTo,
    FormInput,
    FormFill,
    Eval,
    Console,
    Tabs,
    NewTab,
    Tab,
    SetViewport,
    Close,
}

/// Unknown fields are refused rather than ignored: `delta` instead of
/// `delta_y` would otherwise scroll by nothing and report success.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Args {
    action: Action,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    x: Option<i64>,
    #[serde(default)]
    y: Option<i64>,
    #[serde(default)]
    to_x: Option<i64>,
    #[serde(default)]
    to_y: Option<i64>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    keys: Option<String>,
    #[serde(default)]
    button: Option<String>,
    #[serde(default)]
    count: Option<u32>,
    #[serde(default)]
    delta_x: Option<i64>,
    #[serde(default)]
    delta_y: Option<i64>,
    #[serde(default)]
    script: Option<String>,
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    tab: Option<usize>,
    /// `ref` is a keyword, and the wire name is what matters.
    #[serde(default, rename = "ref")]
    reference: Option<String>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    root_ref: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    max_items: Option<usize>,
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    fields: Option<Vec<Field>>,
    #[serde(default)]
    screenshot: Option<bool>,
    #[serde(default)]
    headless: Option<bool>,
    #[serde(default)]
    ignore_https_errors: Option<bool>,
    #[serde(default)]
    fresh_profile: Option<bool>,
    /// Keep one profile across launches: cookies, site data and history
    /// accumulate, as in a browser a person uses. First action only, like
    /// fresh_profile and headless.
    #[serde(default)]
    persistent: Option<bool>,
    #[serde(default)]
    viewport: Option<String>,
    #[serde(default)]
    wait_for: Option<readiness::WaitFor>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// Who is calling, when several callers share this browser: the script
    /// SDK sends one token per script run.
    #[serde(default)]
    owner: Option<String>,
}

/// One field of a `form_fill`.
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Field {
    #[serde(rename = "ref")]
    reference: String,
    value: Value,
}

fn need<T>(value: Option<T>, action: &str, what: &str) -> Result<T> {
    value.ok_or_else(|| anyhow!("`{action}` needs `{what}`"))
}

fn point(args: &Args, action: &str) -> Result<(i64, i64)> {
    Ok((need(args.x, action, "x")?, need(args.y, action, "y")?))
}

/// A ref, or a point, and never both.
///
/// Both would be a call whose author did not decide, and picking one for them
/// means acting somewhere they did not ask.
fn target(args: &Args, action: &str) -> Result<Target> {
    match (&args.reference, args.x, args.y) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            bail!("`{action}` takes `ref` or `x`/`y`, not both")
        }
        (Some(reference), _, _) => Ok(Target::Ref(reference.clone())),
        (None, _, _) => {
            let (x, y) = point(args, action)?;
            Ok(Target::Point { x, y })
        }
    }
}

fn reference(args: &Args, action: &str) -> Result<String> {
    need(args.reference.clone(), action, "ref")
}

/// `example.com` is a URL to everyone but a URL parser.
fn url(given: &str) -> String {
    let given = given.trim();
    let has_scheme = given
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.is_empty() && !scheme.contains([' ', '/']));
    if has_scheme
        || given.starts_with("about:")
        || given.starts_with("data:")
        || given.starts_with("file:")
    {
        return given.to_string();
    }
    format!("https://{given}")
}

/// Evaluate an expression and render whatever came back.
/// Hand files to an `<input type=file>`.
///
/// The only form control no script can set: a page cannot assign `.files`,
/// and a click opens a native dialog. `input.setFiles` is the protocol's way
/// in, and it wants a handle to the element rather than a description — so the
/// element is evaluated to as a node, once, for this.
async fn set_files(
    client: &bidi::Client,
    context: &str,
    reference: &str,
    value: &Value,
    multiple: bool,
    cwd: &Path,
) -> Result<String> {
    let given: Vec<&str> = match value {
        Value::String(one) => vec![one.as_str()],
        Value::Array(many) => many.iter().filter_map(Value::as_str).collect(),
        _ => bail!("{reference} is a file input: the value must be a path, or a list of paths"),
    };
    if given.is_empty() {
        bail!("{reference} is a file input: the value must be a path, or a list of paths");
    }
    if given.len() > 1 && !multiple {
        bail!("{reference} takes one file, and {} were given", given.len());
    }
    // Absolute, and real: the browser resolves nothing against our directory,
    // and a path that is not there fails inside it with less to say.
    let mut files = Vec::with_capacity(given.len());
    for path in given {
        let full = cwd.join(path);
        let full = std::fs::canonicalize(&full)
            .with_context(|| format!("{reference}: no file at {}", full.display()))?;
        if !full.is_file() {
            bail!("{reference}: {} is not a file", full.display());
        }
        files.push(full);
    }

    let (shared, owner) = resolve_shared(client, context, reference).await?;
    // Handed over in the context that owns the element — a same-origin
    // frame's, for a ref listed "(in frame)" — or Firefox cannot find it.
    client
        .call(
            "input.setFiles",
            json!({
                "context": owner.as_deref().unwrap_or(context),
                "element": { "sharedId": shared },
                "files": files.iter().map(|f| f.to_string_lossy()).collect::<Vec<_>>(),
            }),
        )
        .await
        .with_context(|| format!("{reference}: the browser refused the files"))?;
    // Read back what the control holds: names, since that is what the page
    // will show.
    let raw = eval(client, context, &refs::file_names(reference)?).await?;
    refs::parse_set(&raw)
}

async fn resolve_shared(
    client: &bidi::Client,
    context: &str,
    reference: &str,
) -> Result<(String, Option<String>)> {
    let node = client
        .call(
            "script.evaluate",
            json!({
                "expression": refs::node_of(reference)?,
                "target": { "context": context, "sandbox": TOOL_SANDBOX },
                "awaitPromise": false,
            }),
        )
        .await?;
    if node["type"] == "exception" {
        bail!(
            "{}",
            node["exceptionDetails"]["text"]
                .as_str()
                .unwrap_or("the script threw")
        );
    }
    let Some(resolved) = refs::parse_node(&node["result"]) else {
        // The script answered with a reason instead of the element.
        let why = refs::parse_set(&render(&node["result"]))
            .err()
            .map(|e| e.to_string())
            .unwrap_or_else(|| "the page did not return the element".to_string());
        bail!("{reference}: {why}");
    };
    Ok(resolved)
}

async fn mark_secret_in_recorder(
    client: &bidi::Client,
    context: &str,
    reference: &str,
) -> Result<()> {
    let (shared, owner) = resolve_shared(client, context, reference).await?;
    let result = client
        .call(
            "script.callFunction",
            json!({
                "functionDeclaration": format!("(el) => {{\n  {}\n}}", refs::MARK_SECRET_BODY),
                "arguments": [{ "sharedId": shared }],
                "target": {
                    "context": owner.as_deref().unwrap_or(context),
                    "sandbox": live::RECORDER_SANDBOX,
                },
                "awaitPromise": false,
            }),
        )
        .await?;
    if result["type"] == "exception" {
        bail!(
            "{}",
            result["exceptionDetails"]["text"]
                .as_str()
                .unwrap_or("the script threw")
        );
    }
    Ok(())
}

async fn focus_page(client: &bidi::Client, context: &str) -> Result<()> {
    client
        .call("browsingContext.activate", json!({ "context": context }))
        .await?;
    // Activating an already-selected tab can leave focus in the address bar.
    // Some browser pages refuse scripts; coordinate input must remain usable there.
    let _ = eval(client, context, "document.hasFocus() || window.focus()").await;
    Ok(())
}

async fn eval(client: &bidi::Client, context: &str, expression: &str) -> Result<String> {
    Ok(render(&eval_value(client, context, expression).await?))
}

/// Evaluate a tool-internal script in the `"bruh"` BiDi sandbox realm so
/// tool state leaves zero footprint in the page's main world.
async fn eval_value(client: &bidi::Client, context: &str, expression: &str) -> Result<Value> {
    // The tool's own scripts answer in strings and short lists.
    evaluate_in(client, context, expression, 2, Some(TOOL_SANDBOX)).await
}

/// Evaluate a script in the page's main world (used by `compat::install` to
/// initialize `Navigator.prototype.webdriver` on the initial blank realm).
pub(crate) async fn eval_main_world(
    client: &bidi::Client,
    context: &str,
    expression: &str,
) -> Result<String> {
    Ok(render(
        &evaluate_in(client, context, expression, 2, None).await?,
    ))
}

/// A caller's own `eval`: runs in the page's main world and returns data
/// nested as deep as data nests.
async fn eval_deep(client: &bidi::Client, context: &str, expression: &str) -> Result<Value> {
    evaluate_in(client, context, expression, remote::DEPTH, None).await
}

async fn evaluate_in(
    client: &bidi::Client,
    context: &str,
    expression: &str,
    depth: u64,
    sandbox: Option<&str>,
) -> Result<Value> {
    let target = match sandbox {
        Some(name) => json!({ "context": context, "sandbox": name }),
        None => json!({ "context": context }),
    };
    let result = client
        .call(
            "script.evaluate",
            json!({
                "expression": expression,
                "target": target,
                // A model writing `fetch(...)` means the answer, not the promise.
                "awaitPromise": true,
                // Enough structure to be useful, not enough to serialize a DOM.
                "serializationOptions": { "maxDomDepth": 0, "maxObjectDepth": depth },
            }),
        )
        .await?;

    if result["type"] == "exception" {
        let text = result["exceptionDetails"]["text"]
            .as_str()
            .unwrap_or("the script threw");
        return Err(ScriptException(text.to_string()).into());
    }
    Ok(result["result"].clone())
}

/// `JSON.stringify` in the page throws on the back-references real page data
/// has (rows pointing at their list). `eval` serializes values itself and marks
/// a cycle `"[circular]"`, so the fix is to return the value, and the failure
/// says so instead of only repeating the page's error.
fn cyclic_hint(error: anyhow::Error) -> anyhow::Error {
    if error.downcast_ref::<ScriptException>().is_some()
        && format!("{error}").to_ascii_lowercase().contains("cyclic")
    {
        return anyhow!(
            "{error} — JSON.stringify in the page cannot serialize back-references. Return the \
             value itself instead: eval converts it to JSON and writes each cycle as \"[circular]\""
        );
    }
    error
}

/// The evaluated script threw, as opposed to the protocol failing: readiness
/// retries one of these while a document is being replaced.
#[derive(Debug)]
pub(crate) struct ScriptException(String);

impl std::fmt::Display for ScriptException {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScriptException {}

/// Which caller last changed one tab's page, and what each caller last saw.
#[derive(Default)]
struct TabOwners {
    /// Bumped whenever a call leaves the tab on a different page.
    generation: u64,
    /// The owner (`""` for a call without one) of the last change.
    changed_by: String,
    url: Option<String>,
    /// The generation each owner's last call on this tab left it at.
    seen: HashMap<String, u64>,
}

/// More owners than this on one tab, and the ones not involved in its last
/// change are forgotten: a forgotten owner is treated as new to the tab.
const OWNERS_MAX: usize = 64;

/// An `eval` answer as plain JSON: one bounded line for the model, one object
/// for code (`docs/specs/browser.md`, Actions).
/// What an action hands code beyond the fields every tab-scoped action has
/// (`docs/specs/browser.md#what-code-receives`). An action without one says
/// what happened in `result`.
enum Code {
    Eval(Evaluated),
    /// The whole page text, bounded for code by [`text_code`].
    Text(String),
    /// A `read_page` listing, from [`refs::read_code`].
    Page(Value),
    Console(Vec<String>),
    /// `tabs`, which is session-wide and has no location.
    Tabs(Vec<Value>),
}

/// The page text code receives: up to the code limit rather than the model's
/// cut, then cut on a character boundary and marked.
fn text_code(mut text: String) -> Value {
    let truncated = cut_json_string(&mut text);
    json!({ "text": text, "truncated": truncated })
}

/// Keep a UTF-8 prefix that fits after JSON escaping, including both quotes.
fn cut_json_string(text: &mut String) -> bool {
    let mut bytes = 2;
    for (offset, ch) in text.char_indices() {
        bytes += match ch {
            '"' | '\\' | '\u{08}' | '\t' | '\n' | '\u{0c}' | '\r' => 2,
            '\u{00}'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if bytes > EVAL_VALUE_MAX {
            text.truncate(offset);
            return true;
        }
    }
    false
}

fn bound_eval_text_result(mut result: Value, cut_note: Option<&str>) -> Value {
    if result.to_string().len() > EVAL_TEXT_RESULT_MAX {
        if let Some(fields) = result.as_object_mut() {
            fields.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "value" | "type" | "text" | "truncated" | "readiness"
                )
            });
        }
        result["url"] = Value::Null;
        result["title"] = Value::Null;
        let note = "oversized reply metadata omitted";
        result["note"] = match cut_note {
            Some(cut) => json!(format!("{cut}\n{note}")),
            None => json!(note),
        };
    }
    result
}

struct Evaluated {
    /// The protocol type of the result, so `undefined` and `null` stay apart.
    kind: String,
    value: Value,
    cut: Option<remote::Cut>,
}

impl Evaluated {
    fn from_remote(remote: &Value) -> Self {
        let plain = remote::plain(remote, EVAL_VALUE_MAX);
        Evaluated {
            kind: remote["type"].as_str().unwrap_or("undefined").to_string(),
            value: plain.value,
            cut: plain.cut,
        }
    }

    /// `result: …` — a string as itself, unquoted; anything else as compact
    /// JSON. Bounded: the model is glancing, and code has the value.
    fn line(&self) -> String {
        let shown = match (&self.value, self.kind.as_str()) {
            (_, "undefined") => "undefined".to_string(),
            (Value::String(text), _) => text.clone(),
            (value, _) => value.to_string(),
        };
        let mut line = format!("result: {}", truncate(shown, EVAL_MAX));
        match self.cut {
            Some(remote::Cut::Depth) => line.push_str(&format!("\n[{}]", depth_note())),
            Some(remote::Cut::Size) => line.push_str(&format!(
                "\n[the whole value is larger than {EVAL_VALUE_MAX} bytes as JSON, so later \
                 parts are not shown; ask the page for less]"
            )),
            None => {}
        }
        line
    }

    /// What code receives, before the location every action adds. Never the
    /// model's 4,000-byte cut: a fragment of a JSON string is not JSON, and a
    /// caller about to parse it has to know.
    fn code(self) -> Value {
        let mut note = match self.cut {
            Some(remote::Cut::Depth) => Some(depth_note()),
            Some(remote::Cut::Size) => Some(format!(
                "the value is larger than {EVAL_VALUE_MAX} bytes as JSON, the limit for code; \
                 return less from the page — a slice, a filter, or one page of results at a time"
            )),
            None => None,
        };
        let mut value = match self.cut {
            Some(remote::Cut::Size) => Value::Null,
            _ => self.value,
        };
        let bytes = value.to_string().len();
        if bytes > EVAL_VALUE_MAX {
            let what = if let Value::String(text) = &mut value {
                cut_json_string(text);
                format!("the string is cut to its first {} bytes", text.len())
            } else {
                value = Value::Null;
                "it is null here".to_string()
            };
            note = Some(format!(
                "the value is {bytes} bytes as JSON, over the {EVAL_VALUE_MAX}-byte limit for \
                 code, so {what}; return less from the page — a slice, a filter, or one page of \
                 results at a time"
            ));
        }
        let mut code = json!({
            "value": value,
            "type": self.kind,
            "truncated": note.is_some(),
        });
        if let Some(note) = note {
            code["note"] = json!(note);
        }
        code
    }
}

fn depth_note() -> String {
    format!(
        "nested deeper than {} levels: the deeper parts are \"[object]\" or \"[array]\"",
        remote::DEPTH
    )
}

/// No-break spaces look like spaces and match nothing written with one: a
/// price printed `2.459\u{a0}€` fails `/\d+ €/`. U+202F is the narrow one,
/// French's thousands separator and some locales' currency gap.
fn plain_spaces(text: String) -> String {
    const NO_BREAK: [char; 2] = ['\u{a0}', '\u{202f}'];
    if text.contains(NO_BREAK) {
        text.replace(NO_BREAK, " ")
    } else {
        text
    }
}

/// Where a point really is: the browsing context whose document is under it,
/// and the point in that document's coordinates.
///
/// The page can see into a same-origin frame and the scripts do; it cannot see
/// into a cross-origin one, and the protocol can. So each cross-origin frame
/// under the point is followed into its own context, as deep as they nest.
struct Spot {
    context: String,
    x: i64,
    y: i64,
    /// The innermost cross-origin frame followed, by label.
    frame: Option<String>,
    /// The point is over a cross-origin frame that could not be followed into,
    /// so nothing measured from here describes what is under it.
    lost: Option<String>,
    /// Every document the point passed through on the way to `context`, the
    /// tab first, each with the point in its own coordinates.
    above: Vec<(String, i64, i64)>,
}

impl Spot {
    fn name(&self, what: &str) -> String {
        match &self.frame {
            Some(label) => refs::in_frame(what, label),
            None => what.to_string(),
        }
    }
}

/// A child frame under the point that the page cannot name, and the point in
/// its coordinates.
///
/// Hit-testing from the page stops at a closed shadow root's host, so a frame
/// inside one (Cloudflare Turnstile's checkbox) is invisible to
/// [`refs::cross_frame_at`]. Firefox does not route input sent to a parent
/// into an out-of-process child, so a click there silently went nowhere. The
/// protocol still lists the child, and the child knows where it is on screen.
async fn hidden_frame_at(
    client: &bidi::Client,
    context: &str,
    x: i64,
    y: i64,
) -> Option<(String, i64, i64)> {
    let tree = client
        .call(
            "browsingContext.getTree",
            json!({ "root": context, "maxDepth": 1 }),
        )
        .await
        .ok()?;
    let children: Vec<String> = tree["contexts"][0]["children"]
        .as_array()?
        .iter()
        .filter_map(|c| c["context"].as_str().map(str::to_string))
        .collect();
    if children.is_empty() {
        return None;
    }
    let reachable = refs::parse_windows(
        &eval_value(client, context, refs::REACHABLE_FRAMES)
            .await
            .ok()?,
    );
    let parent =
        refs::parse_inner_screen(&eval_value(client, context, refs::INNER_SCREEN).await.ok()?)?;
    for child in children.iter().filter(|c| !reachable.contains(c)) {
        let Ok(v) = eval_value(client, child, refs::INNER_SCREEN).await else {
            continue;
        };
        let Some([left, top, width, height]) = refs::parse_inner_screen(&v) else {
            continue;
        };
        let local_x = x as f64 - (left - parent[0]);
        let local_y = y as f64 - (top - parent[1]);
        if (0.0..width).contains(&local_x) && (0.0..height).contains(&local_y) {
            return Some((
                child.clone(),
                local_x.round() as i64,
                local_y.round() as i64,
            ));
        }
    }
    None
}

async fn spot(client: &bidi::Client, context: &str, x: i64, y: i64) -> Spot {
    let mut spot = Spot {
        context: context.to_string(),
        x,
        y,
        frame: None,
        lost: None,
        above: Vec::new(),
    };
    for _ in 0..refs::FRAME_DEPTH {
        // A page that will not run the script is treated as having no frames:
        // the measurement that follows fails or succeeds on its own terms.
        let Ok(v) = eval_value(client, &spot.context, &refs::cross_frame_at(spot.x, spot.y)).await
        else {
            break;
        };
        match refs::parse_frame_at(&v) {
            refs::FrameAt::Here => {
                match hidden_frame_at(client, &spot.context, spot.x, spot.y).await {
                    Some((context, x, y)) => {
                        spot.above.push((spot.context, spot.x, spot.y));
                        spot = Spot {
                            context,
                            x,
                            y,
                            frame: Some("a frame in a closed shadow root".into()),
                            lost: None,
                            above: spot.above,
                        };
                    }
                    None => break,
                }
            }
            refs::FrameAt::Frame { frame, x, y } => {
                spot.above.push((spot.context, spot.x, spot.y));
                spot = Spot {
                    context: frame.context,
                    x,
                    y,
                    frame: Some(frame.label),
                    lost: None,
                    above: spot.above,
                };
            }
            refs::FrameAt::Unaddressable(label) => {
                spot.lost = Some(label);
                break;
            }
        }
    }
    spot
}

/// Where input for a point has to be sent to arrive where the point is: a
/// browsing context, and the point in its coordinates.
///
/// Firefox hit-tests input sent to a document from that document down,
/// through every frame that shares its process, exactly as it does a person's
/// click. It does not cross into a frame in another process: sent to the tab,
/// a click over a frame from another site stops at the `<iframe>` element.
/// Sent to that frame's own context instead, it arrives. But a cross-origin
/// frame from the *same* site shares its parent's process — payments.google.com
/// inside adsense.google.com — and input sent to its own context is placed by
/// where Firefox's view of the frame sits, which ignores CSS transforms above
/// it: under a `transform` the click lands in the parent, beside the frame,
/// and nothing anywhere says so.
///
/// Nothing a page can see says which process a frame is in, so the browser is
/// asked. A pointer moved onto the point in each document above the frame, the
/// tab first, either reaches the frame's document or it does not; input goes
/// to the first that reaches it, as a person's would, and to the frame's own
/// context when none does or the frame will not be listened to.
async fn route(client: &bidi::Client, spot: &Spot) -> (String, i64, i64) {
    let own = (spot.context.clone(), spot.x, spot.y);
    if spot.above.is_empty()
        || eval_value(client, &spot.context, refs::POINTER_PROBE)
            .await
            .is_err()
    {
        return own;
    }
    let mut reached = None;
    for (context, x, y) in &spot.above {
        let moved = client
            .call(
                "input.performActions",
                json!({ "context": context, "actions": input::probe(*x, *y) }),
            )
            .await;
        if moved.is_err() {
            continue;
        }
        let heard = eval_value(client, &spot.context, refs::POINTER_HEARD).await;
        if heard.is_ok_and(|v| v["value"] == true) {
            reached = Some((context.clone(), *x, *y));
            break;
        }
    }
    let _ = eval_value(client, &spot.context, refs::POINTER_PROBE_END).await;
    reached.unwrap_or(own)
}

/// Resolve native focus without clicking or activating a different frame. Keys
/// also belong to a non-editable focused document; typing requires an editor.
/// The temporary ref shares explicit refs' readback and sensitive-value handling.
async fn focused_target(
    client: &bidi::Client,
    context: &str,
    require_editable: bool,
) -> Result<(String, Option<String>)> {
    let mut context = context.to_string();
    for _ in 0..=refs::FRAME_DEPTH {
        let value = eval_value(
            client,
            &context,
            r#"(() => {
            let el = document.activeElement;
            for (let i = 0; el && i < 20; i++) {
                if (el.shadowRoot && el.shadowRoot.activeElement) {
                    el = el.shadowRoot.activeElement; continue;
                }
                if (/^(IFRAME|FRAME)$/.test(el.tagName)) {
                    // Keys belong to the child's browsing context even when
                    // its document is readable from this same-origin parent.
                    return [el.contentWindow, 0, 0, 'focused frame'];
                }
                if (!(el.isContentEditable || /^(INPUT|TEXTAREA)$/.test(el.tagName))) return null;
                if (el.tagName === 'INPUT') {
                    const type = (el.getAttribute('type') || '').toLowerCase();
                    if (['file', 'checkbox', 'radio', 'date', 'time', 'month', 'week',
                         'datetime-local', 'range', 'color', 'submit', 'button', 'reset',
                         'image', 'hidden'].includes(type)) return null;
                }
                const refs = globalThis.__bruhRefs || (globalThis.__bruhRefs = []);
                let index = refs.indexOf(el);
                if (index < 0) index = refs.push(el) - 1;
                const namespace = globalThis.__bruhRefNamespace || (globalThis.__bruhRefNamespace =
                    [...crypto.getRandomValues(new Uint32Array(4))].map(n => n.toString(16).padStart(8, '0')).join('-'));
                return 'ref_' + namespace + '_' + index;
            }
            return null;
        })()"#,
        )
        .await
        .context("could not resolve native focus; no input was sent")?;
        if value["type"] == "string" {
            return Ok((
                context,
                Some(value["value"].as_str().unwrap_or_default().to_string()),
            ));
        }
        match refs::parse_frame_at(&value) {
            refs::FrameAt::Frame { frame, .. } => context = frame.context,
            refs::FrameAt::Here if !require_editable => return Ok((context, None)),
            refs::FrameAt::Unaddressable(_) => {
                bail!("the focused frame could not be addressed; no input was sent")
            }
            _ => bail!(
                "no readable editable control has focus; no text was sent — click a field or use a ref"
            ),
        }
    }
    bail!("focused frame nesting exceeds the supported depth; no input was sent")
}

/// The text of every cross-origin frame in a page, each labelled, read in the
/// frame's own context — the page's own `text` script cannot reach them.
async fn frame_texts(client: &bidi::Client, context: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut queue = vec![(context.to_string(), 0usize)];
    let mut read = 0;
    while let Some((parent, depth)) = queue.pop() {
        if depth >= refs::FRAME_DEPTH {
            continue;
        }
        let Ok(v) = eval_value(client, &parent, &refs::cross_frames()).await else {
            continue;
        };
        for frame in refs::parse_frames(&v) {
            if read >= refs::MAX_FRAMES {
                return out;
            }
            read += 1;
            let frame = match frame {
                Ok(frame) => frame,
                Err(label) => {
                    out.push(format!("[in frame {label}: could not be read]"));
                    continue;
                }
            };
            match eval(client, &frame.context, &refs::page_text()).await {
                Ok(text) if text.trim().is_empty() => {}
                Ok(text) => out.push(format!("[in frame {}]\n{text}", frame.label)),
                Err(_) => out.push(format!("[in frame {}: could not be read]", frame.label)),
            }
            queue.push((frame.context, depth + 1));
        }
    }
    out
}

/// A BiDi `RemoteValue` as one readable line, or several for a structure.
fn render(value: &Value) -> String {
    match value["type"].as_str() {
        Some("string") => value["value"].as_str().unwrap_or_default().to_string(),
        Some("number" | "boolean" | "bigint") => value["value"].to_string(),
        Some("null") => "null".to_string(),
        Some("undefined") => "undefined".to_string(),
        // Arrays, objects, nodes: the structured form is more use to the model
        // than a summary of it would be.
        _ => serde_json::to_string_pretty(value).unwrap_or_else(|_| "?".into()),
    }
}

/// What is under a point in the page, as one short line.
///
/// A coordinate click is otherwise blind: "clicked (412, 318)" is true whether
/// it hit the button, the cookie banner covering it, or nothing at all. The
/// browser knows which, and `elementFromPoint` returns exactly what the click
/// will land on — the topmost element, overlays included.
///
/// Asked *before* the action, because after it the page may have moved on.
async fn element_at(client: &bidi::Client, context: &str, x: i64, y: i64) -> Option<String> {
    // `innerText` is sliced rather than trusted: the topmost element at a point
    // can be a container holding the whole page.
    let script = format!(
        r##"(() => {{
            {sensitive}
            const e = document.elementFromPoint({x}, {y});
            if (!e) return "";
            const tag = e.tagName.toLowerCase();
            const id = e.id ? "#" + e.id : "";
            const name = (e.getAttribute("aria-label") || e.getAttribute("alt")
                || e.getAttribute("placeholder") || (!sensitiveField(e) && e.value) || e.getAttribute("title")
                || safeText(e) || "").trim().replace(/\s+/g, " ").slice(0, 60);
            return name ? tag + id + ' "' + name + '"' : tag + id;
        }})()"##,
        sensitive = refs::SENSITIVE_FIELD,
    );
    let described = eval(client, context, &script).await.ok()?;
    Some(described)
}

/// How to report what a pointer action found there.
fn landed(hit: &Option<String>) -> String {
    match hit.as_deref() {
        // The interesting failure: the coordinates were empty page. A model
        // told only "clicked" would try the same click again.
        Some("") => " — nothing is at that point".to_string(),
        Some(what) => format!(" — on {what}"),
        // The page would not answer. The action still happened.
        None => String::new(),
    }
}

/// The scroll position once it has stopped changing, or once waiting for it to
/// change has stopped being worth it.
async fn settled_scroll(
    client: &bidi::Client,
    context: &str,
    x: i64,
    y: i64,
    before: &refs::Scrolled,
) -> refs::Scrolled {
    let deadline = tokio::time::Instant::now() + SCROLL_WAIT;
    loop {
        let latest = scroll_state(client, context, x, y).await.ok();
        if let Some(latest) = latest {
            if latest.top != before.top
                || latest.left != before.left
                || tokio::time::Instant::now() >= deadline
            {
                return latest;
            }
        } else if tokio::time::Instant::now() >= deadline {
            return before.clone();
        }
        tokio::time::sleep(SCROLL_POLL).await;
    }
}

/// What a wheel did to the scroller at a spot, measured against where it stood.
async fn scroll_outcome(
    client: &bidi::Client,
    at: &Spot,
    before: &refs::Scrolled,
    delta_x: i64,
    delta_y: i64,
) -> Result<String> {
    // A wheel event is handled asynchronously: reading the position straight
    // back races the scroll and reports a page that moved as one that did not.
    // So wait for it to change, briefly, and only then believe it did not.
    let after = settled_scroll(client, &at.context, at.x, at.y, before).await;
    let pos = |s: &refs::Scrolled| {
        if delta_x != 0 && delta_y == 0 {
            format!("x={}", s.left)
        } else {
            format!("y={}", s.top)
        }
    };
    if after.top != before.top || after.left != before.left {
        return Ok(format!(
            "{} is now at {}",
            at.name(&after.what),
            pos(&after)
        ));
    }
    // Nothing moved. Either the wheel was eaten — an extension can do that,
    // and a page that handles wheel itself may ignore a synthetic one — or
    // there is nowhere left to go. The intent was "move this by that much"; do
    // that without a wheel, and only then report a limit.
    let raw = eval(
        client,
        &at.context,
        &refs::scroll_by(at.x, at.y, delta_x, delta_y),
    )
    .await?;
    let direct = refs::parse_scrolled(&raw)?;
    if direct.top != before.top || direct.left != before.left {
        return Ok(format!(
            "the wheel did not move {}, so it was scrolled directly; now at {}",
            at.name(&direct.what),
            pos(&direct)
        ));
    }
    let edge = if delta_y > 0 && before.top >= before.max_top {
        "already at the bottom"
    } else if delta_y < 0 && before.top <= 0 {
        "already at the top"
    } else if delta_x > 0 && before.left >= before.max_left {
        "already at the right edge"
    } else if delta_x < 0 && before.left <= 0 {
        "already at the left edge"
    } else {
        "it did not move even when scrolled directly"
    };
    Ok(format!("{} did not move: {edge}", at.name(&before.what)))
}

/// Where the scroller under a point stands, if the page will say.
async fn scroll_state(
    client: &bidi::Client,
    context: &str,
    x: i64,
    y: i64,
) -> Result<refs::Scrolled> {
    let raw = eval(client, context, &refs::scroll_state(x, y)).await?;
    refs::parse_scrolled(&raw)
}

/// Install the state sampler before an input action.
///
/// Raw mutation counts are the wrong signal: clocks, cursors and animations can
/// mutate forever while nothing the model can act on changes. The fingerprint is
/// deliberately about rendered text and interactive state instead. Sampling it
/// also catches value-property changes which a MutationObserver cannot see.
fn arm_dom_script() -> &'static str {
    r##"(() => {
  const old = globalThis.__bruhDomWatch;
  if (old) old.cancelled = true;

  const selector = 'a[href],button,input,select,textarea,summary,[contenteditable],'
    + '[role],[onclick],[tabindex]:not([tabindex="-1"])';
  const sample = (observation = null) => {
    let hash = 2166136261;
    const add = value => {
      const text = String(value == null ? '' : value);
      for (let i = 0; i < text.length; i++) {
        hash ^= text.charCodeAt(i);
        hash = Math.imul(hash, 16777619);
      }
      hash ^= 31;
      hash = Math.imul(hash, 16777619);
    };
    const seen = new Set();
    let controls = 0;
    const visit = root => {
      if (!root || seen.has(root)) return;
      seen.add(root);
      try {
        const doc = root.ownerDocument || root;
        if (root === doc) {
          add(doc.location && doc.location.href);
          add(doc.title);
          add(observation ? observation.textOf(doc.body || doc.documentElement) : (doc.body ? doc.body.innerText : ''));
          const win = doc.defaultView;
          if (win) { add(Math.round(win.scrollX)); add(Math.round(win.scrollY)); }
        } else if (!observation) {
          for (const child of root.childNodes) add(child.nodeType === 3 ? child.textContent : (child.innerText || ''));
        }
        const active = root.activeElement;
        if (active && (!observation || observation.visible(active))) {
          add('focus'); add(active.tagName); add(active.id); add(active.getAttribute('name'));
        }
        for (const el of root.querySelectorAll(selector)) {
          if (observation && !observation.visible(el)) continue;
          if (controls++ >= 500) break;
          add(el.tagName); add(el.id); add(el.getAttribute('role')); add(el.className);
          add(el.value); add(el.checked); add(el.disabled); add(el.selectedIndex);
          add(el.getAttribute('aria-current')); add(el.getAttribute('aria-selected'));
          add(el.getAttribute('aria-checked')); add(el.getAttribute('aria-expanded'));
          add(el.getAttribute('aria-busy')); add(el.getAttribute('aria-disabled'));
          add(el.getAttribute('hidden')); add(el.getAttribute('style'));
        }
        for (const el of root.querySelectorAll('*')) {
          if (el.shadowRoot) visit(el.shadowRoot);
          if (/^(IFRAME|FRAME)$/.test(el.tagName) && (!observation || observation.visible(el))) {
            try { visit(el.contentDocument); } catch (_) {}
          }
        }
      } catch (_) {}
    };
    visit(document);
    return hash >>> 0;
  };

  const watch = {
    cancelled: false,
    changed: false,
    started: performance.now(),
    last: performance.now(),
    sample,
    signature: sample(),
  };
  globalThis.__bruhDomWatch = watch;
  return 'armed';
})()"##
}

/// Wait for the pre-action fingerprint to stop changing.
fn wait_dom_script() -> String {
    format!(
        r##"(async () => {{
  const watch = globalThis.__bruhDomWatch;
  if (!watch || typeof watch.sample !== 'function') return 'missing';
  const started = performance.now();
  while (!watch.cancelled) {{
    const now = performance.now();
    const latest = watch.sample();
    if (latest !== watch.signature) {{
      watch.signature = latest;
      watch.changed = true;
      watch.last = now;
    }}
    if (now - started >= {DOM_SETTLE_MAX_MS}) break;
    if (now - watch.last >= {DOM_QUIET_MS}
        && (watch.changed || now - started >= {DOM_QUIET_MS})) break;
    await new Promise(resolve => setTimeout(resolve, {DOM_POLL_MS}));
  }}

  // DOM stability precedes paint. Give Firefox two frames to make the capture's
  // pixels agree, but do not wedge on a throttled background tab.
  await new Promise(resolve => {{
    let done = false;
    const finish = () => {{ if (!done) {{ done = true; resolve(); }} }};
    setTimeout(finish, {DOM_POLL_MS});
    requestAnimationFrame(() => requestAnimationFrame(finish));
  }});
  return 'settled';
}})()"##
    )
}

async fn arm_dom_settle(client: &bidi::Client, context: &str) {
    let _ = tokio::time::timeout(DOM_SETTLE_TIMEOUT, eval(client, context, arm_dom_script())).await;
}

async fn settle_dom(client: &bidi::Client, context: &str) {
    // One shared deadline also covers rearming a replacement document. Missing
    // protocol replies must not extend the DOM cap to BiDi's general timeout.
    let _ = tokio::time::timeout(DOM_SETTLE_TIMEOUT, async {
        let wait = wait_dom_script();
        // A cross-document navigation destroyed the watcher along with the old
        // window. Arm the page which actually arrived and measure that one instead.
        if matches!(eval(client, context, &wait).await.as_deref(), Ok("missing")) {
            arm_dom_settle(client, context).await;
            let _ = eval(client, context, &wait).await;
        }
    })
    .await;
}

/// Wait until the document has finished loading, or give up.
///
/// A click that navigates is the common case, not the exception. `readyState`
/// is asked rather than events subscribed to because a cross-document
/// navigation replaces the window: during it, a script can fail outright, and
/// "cannot ask yet" is not "finished". Transient failures get a few retries;
/// the enclosing deadline bounds both protocol questions and polling sleeps.
async fn settle_navigation(client: &bidi::Client, context: &str, within: Duration) {
    let deadline = tokio::time::Instant::now() + within;
    let mut failures = 0;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        match tokio::time::timeout(remaining, eval(client, context, "document.readyState")).await {
            Ok(Ok(state)) if state == "complete" => return,
            // `loading` or `interactive`: it is still arriving, keep waiting.
            Ok(Ok(_)) => failures = 0,
            Ok(Err(_)) => {
                failures += 1;
                if failures >= LOAD_ASK_FAILURES {
                    return;
                }
            }
            Err(_) => return,
        }
        tokio::time::sleep(
            LOAD_POLL.min(deadline.saturating_duration_since(tokio::time::Instant::now())),
        )
        .await;
    }
}

/// Where the tab is, best effort. A page that cannot run a script still gets a
/// result — the action already happened, and losing the URL is not worth
/// failing over.
async fn location(client: &bidi::Client, context: &str) -> Option<(String, String)> {
    let raw = eval(
        client,
        context,
        "JSON.stringify([location.href, document.title])",
    )
    .await
    .ok()?;
    let pair: Vec<String> = serde_json::from_str(&raw).ok()?;
    Some((pair.first()?.clone(), pair.get(1)?.clone()))
}

/// Width and height from a PNG's IHDR, so the result can state the coordinate
/// space rather than assume it.
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

/// Delete screenshots older than `keep`. Returns how many went.
///
/// Takes `now` rather than reading the clock so the sweep is testable, and
/// ignores everything it cannot read: a file that vanished under us, or a
/// directory that is not ours, is not an error worth reporting to a model that
/// asked for a screenshot.
fn prune(dir: &std::path::Path, now: std::time::SystemTime, keep: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut gone = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "png") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|at| now.duration_since(at).is_ok_and(|age| age > keep))
            .unwrap_or(false);
        if stale && std::fs::remove_file(&path).is_ok() {
            gone += 1;
        }
    }
    gone
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() <= max {
        return s;
    }
    let total = s.len();
    let mut cut = max;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
    s.push_str(&format!("\n\n[truncated: {cut} of {total} bytes shown]"));
    s
}

/// Headless unless the user explicitly asks for a window. A browser tool is not
/// a desktop tool: pages, dialogs and screenshots are all driven through BiDi,
/// and a surprise window can steal focus from what the user is doing.
fn headless(env: Option<&str>) -> bool {
    !matches!(env, Some("0" | "false" | "no"))
}

fn mode(headless: bool) -> &'static str {
    if headless { "headless" } else { "headful" }
}

/// Parse a `WxH` viewport. Public because the frontend takes it as a flag and
/// should reject a bad one before a browser is ever started.
pub fn viewport(spec: &str) -> Option<(u32, u32)> {
    let (w, h) = spec.trim().split_once(['x', 'X', ','])?;
    let (w, h) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    // A zero-sized viewport is a browser that can render nothing.
    (w > 0 && h > 0).then_some((w, h))
}

/// The first Firefox on a `PATH`, in preference order.
///
/// Takes the value rather than reading the environment so it can be tested:
/// mutating the environment of a running test binary races every other test in
/// the process.
fn find_binary(path: &std::ffi::OsStr) -> Option<PathBuf> {
    let dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    [
        "firefox",
        "firefox-nightly",
        "firefox-esr",
        "firefox-developer-edition",
    ]
    .into_iter()
    .find_map(|name| {
        dirs.iter()
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> Result<Args, serde_json::Error> {
        serde_json::from_value(v)
    }

    #[tokio::test]
    async fn output_caches_retain_only_live_contexts_and_close_clears_them() {
        let browser = Browser::at(PathBuf::from("firefox"));
        for context in ["live", "closed-1", "closed-2"] {
            browser
                .last_shot
                .lock()
                .await
                .insert(context.into(), (7, PathBuf::from(context)));
            browser.last_elements.lock().await.insert(context.into(), 9);
        }
        browser
            .reconcile_output_caches(&json!({"contexts": [{"context": "live"}]}))
            .await;
        assert_eq!(
            browser
                .last_shot
                .lock()
                .await
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            ["live"]
        );
        assert_eq!(
            browser
                .last_elements
                .lock()
                .await
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            ["live"]
        );
        browser
            .act(args(json!({"action": "close"})).unwrap(), Path::new("."))
            .await
            .unwrap();
        assert!(browser.last_shot.lock().await.is_empty());
        assert!(browser.last_elements.lock().await.is_empty());
    }

    #[test]
    fn the_schema_lists_every_action_the_code_handles() {
        let b = Browser::at(PathBuf::from("firefox"));
        let def = b.definition();
        let listed: Vec<&str> = def.parameters["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();

        // Every advertised action parses into an `Action`, and every `Action`
        // is advertised. A model cannot call what is not in the enum, and an
        // enum entry that does not parse is a guaranteed failed call.
        for name in &listed {
            args(json!({ "action": name })).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        // Spelled out rather than counted: a new action should have to be
        // written down here, where someone will ask whether the description and
        // the plan learned about it too.
        assert_eq!(
            listed,
            [
                "navigate",
                "back",
                "forward",
                "reload",
                "screenshot",
                "click",
                "move",
                "drag",
                "type",
                "key",
                "scroll",
                "text",
                "read_page",
                "scroll_to",
                "form_input",
                "form_fill",
                "eval",
                "console",
                "tabs",
                "new_tab",
                "tab",
                "set_viewport",
                "close",
            ]
        );
        // And every one of them is described, since that is all the model has
        // to go on.
        for name in &listed {
            assert!(
                def.description.contains(&format!("- {name}")),
                "`{name}` is advertised but not described"
            );
        }
        assert_eq!(def.parameters["properties"]["headless"]["type"], "boolean");
        assert_eq!(
            def.parameters["properties"]["ignore_https_errors"]["type"],
            "boolean"
        );
        assert!(def.description.contains("`headless`: true"));
        assert!(def.description.contains("`ignore_https_errors`: true"));
        assert_eq!(
            def.parameters["properties"]["fresh_profile"]["type"],
            "boolean"
        );
        assert!(def.description.contains("`fresh_profile`: true"));
        assert_eq!(def.name, "browser");
        assert_eq!(def.asyncness, Async::Never);
        assert_eq!(def.concurrency, Concurrency::Exclusive);
    }

    /// The description states the screenshot is the size of the coordinate
    /// space. If the viewport changes, the sentence has to change with it, or
    /// the model is told a number that is not true.
    #[test]
    fn the_description_states_the_configured_viewport() {
        let b = Browser::at(PathBuf::from("firefox"));
        let (w, h) = b.current_viewport();
        assert!(b.definition().description.contains(&format!("{w}x{h}")));
    }

    #[test]
    fn forks_share_only_configuration_and_builders_do_not_change_the_parent() {
        let root = Browser::at("unused-firefox".into())
            .with_profile("unused-profile".into())
            .with_shots_in("unused-shots".into())
            .with_viewport(1024, 768)
            .with_headless(false)
            .with_load_wait(Duration::from_millis(17));
        let child = root.fork();
        assert!(Arc::ptr_eq(&root.config, &child.config));
        assert!(root.live.try_lock().unwrap().is_none());
        assert!(child.live.try_lock().unwrap().is_none());
        assert!(child.last_shot.try_lock().unwrap().is_empty());
        assert!(child.last_elements.try_lock().unwrap().is_empty());
        assert_eq!(child.current_viewport(), (1024, 768));
        assert_eq!(child.config.load_wait, Duration::from_millis(17));
        assert!(!child.config.headless);

        let child = child.with_viewport(800, 600).with_headless(true);
        assert!(!Arc::ptr_eq(&root.config, &child.config));
        assert_eq!(root.current_viewport(), (1024, 768));
        assert_eq!(child.fork().current_viewport(), (800, 600));
        assert!(!root.config.headless);
        assert!(child.config.headless);
        assert_ne!(root.shot_path(), child.shot_path());
    }

    /// A captured default configuration, with no process environment changes.
    fn default_browser(home: &Path) -> Browser {
        let (profile, maintenance_home) = startup_profile(Some(home.to_path_buf()), None);
        Browser::from_config(
            Arc::new(Config {
                binary: home.join("unused-firefox"),
                profile,
                maintenance_home,
                default_home: Some(home.to_path_buf()),
                headless: true,
                viewport: DEFAULT_VIEWPORT,
                load_wait: Duration::ZERO,
                shots: home.join("screenshots"),
            }),
            None,
        )
    }

    #[test]
    fn only_a_default_profile_with_a_captured_home_opts_into_maintenance() {
        let home = PathBuf::from("captured-home");
        let explicit = PathBuf::from("explicit-profile");
        assert_eq!(
            startup_profile(Some(home.clone()), None),
            (
                home.join(".bruh/browser/firefox/default"),
                Some(home.clone())
            )
        );
        for home in [None, Some(home)] {
            assert_eq!(
                startup_profile(home, Some(explicit.clone())),
                (explicit.clone(), None)
            );
        }
        assert_eq!(
            startup_profile(None, None),
            (PathBuf::from(".bruh/browser/firefox/default"), None)
        );
    }

    #[test]
    fn constructing_and_forking_unused_defaults_need_no_runtime_or_profile_work() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".bruh/firefox");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("prefs.js"), "legacy").unwrap();
        let root = default_browser(home.path());
        let child = root.fork();
        assert!(Arc::ptr_eq(&root.config, &child.config));
        assert!(child.live.try_lock().unwrap().is_none());
        drop((root, child));
        assert_eq!(
            std::fs::read_to_string(old.join("prefs.js")).unwrap(),
            "legacy"
        );
        assert!(!home.path().join(".bruh/browser").exists());

        let fresh = tempfile::tempdir().unwrap();
        drop(default_browser(fresh.path()).fork());
        assert_eq!(std::fs::read_dir(fresh.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn closing_and_invalid_calls_do_not_run_default_maintenance() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".bruh/firefox");
        let abandoned = home
            .path()
            .join(".bruh/browser/firefox/default-session-0-4294967295-unused");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&abandoned).unwrap();
        let root = default_browser(home.path());
        let child = root.fork();
        child
            .act(args(json!({ "action": "close" })).unwrap(), home.path())
            .await
            .unwrap();
        let error = root
            .act(
                args(json!({ "action": "click", "x": 5 })).unwrap(),
                home.path(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "`click` needs `y`");
        assert!(old.is_dir());
        assert!(abandoned.is_dir());
        assert!(!home.path().join(".bruh/browser/firefox/default").exists());
    }

    #[tokio::test]
    async fn a_fresh_profile_launch_skips_all_default_maintenance() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".bruh/firefox");
        let abandoned = home
            .path()
            .join(".bruh/browser/firefox/default-session-0-4294967295-unused");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&abandoned).unwrap();
        std::fs::write(old.join("prefs.js"), "legacy personal settings").unwrap();
        let browser = default_browser(home.path());
        let error = browser
            .act(
                args(json!({ "action": "text", "fresh_profile": true })).unwrap(),
                home.path(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("starting"), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(old.join("prefs.js")).unwrap(),
            "legacy personal settings"
        );
        assert!(
            abandoned.is_dir(),
            "fresh launch ran the abandoned-profile sweep"
        );
        assert!(!home.path().join(".bruh/browser/firefox/default").exists());

        let empty = tempfile::tempdir().unwrap();
        let browser = default_browser(empty.path());
        assert!(
            browser
                .act(
                    args(json!({ "action": "text", "fresh_profile": true })).unwrap(),
                    empty.path(),
                )
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_dir(empty.path()).unwrap().count(), 0);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn first_launch_preparation_moves_then_resolves_and_sweeps_the_default() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".bruh/firefox");
        let new = home.path().join(".bruh/browser/firefox/default");
        let abandoned = home
            .path()
            .join(".bruh/browser/firefox/default-session-0-4294967295-unused");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&abandoned).unwrap();
        std::fs::write(old.join("prefs.js"), "legacy").unwrap();
        let browser = default_browser(home.path());
        let (profile, note) = browser.launch_profile().await;
        assert_eq!(profile, new);
        assert_eq!(
            std::fs::read_to_string(profile.join("prefs.js")).unwrap(),
            "legacy"
        );
        assert!(!old.exists());
        assert!(!abandoned.exists());
        assert_eq!(
            note.as_deref(),
            Some("browser state: removed 1 abandoned browser profile(s)")
        );
        assert_eq!(browser.launch_profile().await, (new, None));
    }

    #[tokio::test]
    async fn a_retained_legacy_profile_and_its_notice_survive_launch_preparation() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".bruh/firefox");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("lock"), "unknown lock").unwrap();
        let browser = default_browser(home.path());
        let (profile, note) = browser.launch_profile().await;
        assert_eq!(profile, old);
        let combined = launch_note(note, Some("private snapshot".into())).unwrap();
        assert!(combined.contains("browser state: left"), "{combined}");
        assert!(combined.contains("profile may be in use"), "{combined}");
        assert!(combined.ends_with("\nprivate snapshot"), "{combined}");
    }

    #[tokio::test]
    async fn explicit_profiles_skip_maintenance_and_forks_keep_the_captured_default() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".bruh/firefox");
        std::fs::create_dir_all(&old).unwrap();
        let root = default_browser(home.path());
        let explicit = home.path().join("explicit");
        let child = root.fork().with_profile(explicit.clone());
        assert!(child.config.maintenance_home.is_none());
        assert!(child.config.default_home.is_none());
        assert_eq!(root.config.maintenance_home.as_deref(), Some(home.path()));
        assert_eq!(child.fork().launch_profile().await, (explicit, None));
        assert!(old.is_dir());
        assert!(!home.path().join(".bruh/browser").exists());
    }

    #[tokio::test]
    async fn a_default_without_maintenance_still_resolves_a_retained_legacy_profile() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".bruh/firefox");
        std::fs::create_dir_all(&old).unwrap();
        let mut browser = default_browser(home.path());
        // The HOME-absent branch still resolves the default, but does not run
        // maintenance. Inject its captured home rather than changing env/cwd.
        Arc::make_mut(&mut browser.config).maintenance_home = None;
        assert_eq!(browser.launch_profile().await, (old.clone(), None));
        assert!(old.is_dir());
        assert!(!home.path().join(".bruh/browser").exists());
    }

    #[tokio::test]
    async fn maintenance_failures_are_not_launch_preparation_failures() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".bruh"), "not a directory").unwrap();
        let browser = default_browser(home.path());
        let (profile, note) = browser.launch_profile().await;
        assert_eq!(profile, home.path().join(".bruh/browser/firefox/default"));
        let note = note.unwrap();
        assert!(note.starts_with("browser state migration:"), "{note}");
        assert_eq!(launch_note(Some(note.clone()), None), Some(note));
        assert_eq!(launch_note(None, None), None);
        assert_eq!(
            launch_note(None, Some("snapshot".into())),
            Some("snapshot".into())
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn concurrent_default_preparations_keep_the_migrated_profile() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".bruh/firefox");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("prefs.js"), "legacy").unwrap();
        let root = default_browser(home.path());
        let child = root.fork();
        let (root_prepared, child_prepared) =
            tokio::join!(root.launch_profile(), child.launch_profile());
        let new = home.path().join(".bruh/browser/firefox/default");
        assert_eq!(root_prepared.0, new);
        assert_eq!(child_prepared.0, new);
        assert_eq!(
            std::fs::read_to_string(new.join("prefs.js")).unwrap(),
            "legacy"
        );
        assert!(!old.exists());
    }

    #[test]
    fn a_misspelled_argument_is_refused_rather_than_ignored() {
        let err = args(json!({ "action": "scroll", "delta": 300 })).unwrap_err();
        assert!(err.to_string().contains("delta"), "{err}");
    }

    #[test]
    fn an_unknown_action_says_what_the_choices_are() {
        let err = args(json!({ "action": "teleport" }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("navigate"), "{err}");
    }

    #[test]
    fn missing_coordinates_name_the_action_and_the_argument() {
        let a = args(json!({ "action": "click", "x": 5 })).unwrap();
        let err = point(&a, "click").unwrap_err().to_string();
        assert_eq!(err, "`click` needs `y`");
    }

    #[test]
    fn a_bare_host_becomes_https() {
        assert_eq!(url("example.com"), "https://example.com");
        assert_eq!(url("  example.com/x?y=1 "), "https://example.com/x?y=1");
        assert_eq!(url("https://example.com"), "https://example.com");
        assert_eq!(url("http://localhost:3000"), "http://localhost:3000");
        assert_eq!(url("about:blank"), "about:blank");
        assert_eq!(url("file:///tmp/x.html"), "file:///tmp/x.html");
        // A path with a colon in it is not a scheme.
        assert_eq!(url("localhost:3000"), "https://localhost:3000");
    }

    #[test]
    fn what_a_pointer_action_landed_on_is_reported_or_left_out() {
        assert_eq!(
            landed(&Some("button \"Publish\"".into())),
            " — on button \"Publish\""
        );
        // The interesting failure: empty page. A model told only "clicked"
        // would try the same coordinates again.
        assert_eq!(landed(&Some(String::new())), " — nothing is at that point");
        // A page that would not answer says nothing rather than guessing.
        assert_eq!(landed(&None), "");
    }

    #[test]
    fn identical_bytes_fingerprint_the_same_and_different_ones_do_not() {
        assert_eq!(fingerprint(b"iVBORw0KGgo"), fingerprint(b"iVBORw0KGgo"));
        assert_ne!(fingerprint(b"iVBORw0KGgo"), fingerprint(b"iVBORw0KGgp"));
        // Length alone must not decide it.
        assert_ne!(fingerprint(b""), fingerprint(b"\0"));
    }

    #[test]
    fn remote_values_render_as_themselves() {
        assert_eq!(render(&json!({ "type": "string", "value": "hi" })), "hi");
        assert_eq!(render(&json!({ "type": "number", "value": 42 })), "42");
        assert_eq!(render(&json!({ "type": "boolean", "value": true })), "true");
        assert_eq!(render(&json!({ "type": "null" })), "null");
        assert_eq!(render(&json!({ "type": "undefined" })), "undefined");
        // A structure keeps its structure.
        let array =
            render(&json!({ "type": "array", "value": [{ "type": "number", "value": 1 }] }));
        assert!(array.contains("array"), "{array}");
    }

    #[test]
    fn eval_answers_the_model_in_a_line_and_code_in_an_object() {
        let remote = json!({ "type": "object", "value": [
            ["flights", { "type": "array", "value": [{ "type": "number", "value": 2459 }] }],
            ["cheapest", { "type": "string", "value": "LH" }],
        ]});
        let evaluated = Evaluated::from_remote(&remote);
        // The page's key order, not sorted, for the model and for code.
        assert_eq!(
            evaluated.line(),
            r#"result: {"flights":[2459],"cheapest":"LH"}"#
        );
        let code = evaluated.code();
        assert_eq!(
            code["value"].to_string(),
            r#"{"flights":[2459],"cheapest":"LH"}"#
        );
        assert_eq!(
            code,
            json!({
                "value": { "cheapest": "LH", "flights": [2459] },
                "type": "object",
                "truncated": false,
            })
        );

        // A string reads as itself; undefined stays apart from null.
        let text = Evaluated::from_remote(&json!({ "type": "string", "value": "hi" }));
        assert_eq!(text.line(), "result: hi");
        let undefined = Evaluated::from_remote(&json!({ "type": "undefined" }));
        assert_eq!(undefined.line(), "result: undefined");
        let code = undefined.code();
        assert_eq!(code["value"], Value::Null);
        assert_eq!(code["type"], "undefined");
    }

    #[test]
    fn eval_code_keeps_what_the_model_line_cuts_and_says_when_it_cuts() {
        // A JSON string longer than the model's line: the model gets a head
        // and a notice, code the whole string, still parseable.
        let rows: Vec<Value> = (0..400)
            .map(|n| json!({ "row": n, "price": "2.459 €" }))
            .collect();
        let encoded = Value::Array(rows.clone()).to_string();
        assert!(encoded.len() > EVAL_MAX);
        let evaluated = Evaluated::from_remote(&json!({ "type": "string", "value": encoded }));
        assert!(
            evaluated.line().contains("[truncated: "),
            "{}",
            evaluated.line()
        );
        let code = evaluated.code();
        assert_eq!(code["truncated"], false);
        assert_eq!(
            serde_json::from_str::<Value>(code["value"].as_str().unwrap()).unwrap(),
            Value::Array(rows)
        );

        let long = "x".repeat(300_000);
        let code = Evaluated::from_remote(&json!({ "type": "string", "value": long })).code();
        assert_eq!(code["truncated"], false);
        assert_eq!(code["value"], long);

        // Past the code limit: a string keeps its head, anything else is null,
        // and both say so.
        let huge = "x".repeat(EVAL_VALUE_MAX + 10);
        let code = Evaluated::from_remote(&json!({ "type": "string", "value": huge })).code();
        assert_eq!(code["truncated"], true);
        assert!(code["value"].as_str().unwrap().len() <= EVAL_VALUE_MAX);
        assert!(
            code["note"].as_str().unwrap().contains("over the"),
            "{code}"
        );
        let many: Vec<Value> = (0..EVAL_VALUE_MAX / 8)
            .map(|_| json!({ "type": "string", "value": "abcdefgh" }))
            .collect();
        let code = Evaluated::from_remote(&json!({ "type": "array", "value": many })).code();
        assert_eq!(code["truncated"], true);
        assert_eq!(code["value"], Value::Null);
        assert!(
            code["note"].as_str().unwrap().contains("return less"),
            "{code}"
        );

        // Past the node budget, the model's line says the rest is missing.
        let nodes: Vec<Value> = (0..EVAL_VALUE_MAX + 1)
            .map(|_| json!({ "type": "null" }))
            .collect();
        let over = Evaluated::from_remote(&json!({ "type": "array", "value": nodes }));
        assert!(over.line().contains("larger than"), "{}", over.line());
        let code = over.code();
        assert_eq!(
            (code["truncated"].clone(), code["value"].clone()),
            (json!(true), Value::Null)
        );
    }

    #[test]
    fn code_text_limit_counts_escapes_and_preserves_character_boundaries() {
        let long = "x".repeat(300_000);
        let code = text_code(long.clone());
        assert_eq!(code, json!({ "text": long, "truncated": false }));

        let prefix = "\0".repeat(87_380) + "xxxxx";
        let code = text_code(prefix.clone() + "é");
        assert_eq!(code["truncated"], true);
        assert!(code["text"].as_str() == Some(prefix.as_str()));
        assert_eq!(code["text"].to_string().len(), 512 * 1024 - 1);
    }

    #[test]
    fn page_text_has_plain_spaces_where_the_page_had_no_break_ones() {
        assert_eq!(plain_spaces("2.459\u{a0}€".into()), "2.459 €");
        assert_eq!(plain_spaces("1\u{202f}234\u{a0}\u{a0}x".into()), "1 234  x");
        assert_eq!(
            plain_spaces("tab\tand\u{2003}em".into()),
            "tab\tand\u{2003}em"
        );
    }

    #[test]
    fn png_dimensions_come_from_the_header() {
        // Signature, IHDR length, "IHDR", then 1280x800.
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1280u32.to_be_bytes());
        png.extend_from_slice(&800u32.to_be_bytes());
        assert_eq!(png_size(&png), Some((1280, 800)));

        assert_eq!(png_size(b"not a png at all, not even close"), None);
        assert_eq!(png_size(b"\x89PNG\r\n\x1a\n"), None);
    }

    #[test]
    fn a_browser_that_ended_says_so_and_why_on_the_next_start() {
        let died = Died {
            headless: false,
            ignore_https_errors: false,
            fresh_profile: false,
            persistent: false,
            why: Some("the browser connection failed: boom".into()),
        };
        let note = restarted(Some(&died), false, Some("private copy".into())).unwrap();
        assert!(
            note.starts_with("the previous browser ended (the browser connection failed: boom)"),
            "{note}"
        );
        assert!(note.contains("new headful one"), "{note}");
        assert!(note.contains("logins are gone"), "{note}");
        assert!(note.ends_with("\nprivate copy"), "{note}");

        // A first start, or a close the model asked for, has nothing to explain.
        assert_eq!(restarted(None, true, None), None);
        assert_eq!(
            restarted(None, true, Some("private copy".into())).as_deref(),
            Some("private copy")
        );
        let unexplained = Died { why: None, ..died };
        assert!(
            restarted(Some(&unexplained), true, None)
                .unwrap()
                .contains("no reason recorded")
        );
    }

    #[test]
    fn headless_is_the_default_and_only_an_explicit_no_shows_a_window() {
        assert!(headless(None));
        assert!(headless(Some("1")));
        assert!(headless(Some("true")));
        assert!(headless(Some("maybe")));
        assert!(!headless(Some("0")));
        assert!(!headless(Some("false")));
        assert!(!headless(Some("no")));
    }

    #[test]
    fn a_viewport_is_two_positive_numbers() {
        assert_eq!(viewport("1440x900"), Some((1440, 900)));
        assert_eq!(viewport(" 800 , 600 "), Some((800, 600)));
        assert_eq!(viewport("1440X900"), Some((1440, 900)));
        assert_eq!(viewport("1440"), None);
        assert_eq!(viewport("0x600"), None);
        assert_eq!(viewport("wide x tall"), None);
    }

    #[test]
    fn old_screenshots_are_swept_and_nothing_else_is() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.png", "b.png"] {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        // Not ours, and not to be deleted on the way past.
        std::fs::write(dir.path().join("notes.txt"), "keep me").unwrap();
        std::fs::create_dir(dir.path().join("sub.png")).unwrap();

        let now = std::time::SystemTime::now();

        // Nothing is old enough yet.
        assert_eq!(prune(dir.path(), now, Duration::from_secs(3600)), 0);
        assert!(dir.path().join("a.png").exists());

        // Everything is, with no grace at all.
        assert_eq!(
            prune(dir.path(), now + Duration::from_secs(1), Duration::ZERO),
            2
        );
        assert!(!dir.path().join("a.png").exists());
        assert!(
            dir.path().join("notes.txt").exists(),
            "deleted something that was not a shot"
        );
        assert!(dir.path().join("sub.png").is_dir(), "removed a directory");
    }

    /// A missing directory is the normal case on a first run, and not a failure.
    #[test]
    fn sweeping_a_directory_that_is_not_there_does_nothing() {
        assert_eq!(
            prune(
                std::path::Path::new("/nonexistent/shots"),
                std::time::SystemTime::now(),
                Duration::ZERO
            ),
            0
        );
    }

    #[test]
    fn truncation_reports_itself_and_never_splits_a_character() {
        assert_eq!(truncate("short".into(), 10), "short");
        let cut = truncate("aa🦀bb".into(), 3);
        assert!(cut.contains("truncated"), "{cut}");
        for max in 1..8 {
            let _ = truncate("aa🦀bb".into(), max);
        }
    }

    /// `close` is the one action that must work without starting a browser: it
    /// would be absurd to launch Firefox in order to shut it down.
    #[tokio::test]
    async fn closing_a_browser_that_was_never_open_is_not_an_error() {
        let b = Browser::at(PathBuf::from("/nonexistent/firefox"));
        let out = b
            .act(args(json!({ "action": "close" })).unwrap(), Path::new("."))
            .await
            .unwrap();
        assert_eq!(out.text, "no browser was open");
        assert!(!out.is_error);
    }

    /// No browser on the machine has to be a tool failure the model can read,
    /// not a panic and not a hang.
    #[tokio::test]
    async fn a_missing_binary_fails_as_data() {
        let b = Browser::at(PathBuf::from("/nonexistent/firefox"));
        let out = b.run(json!({ "action": "screenshot" }), &ctx()).await;
        match out {
            ToolOut::Done(d) => {
                assert!(d.is_error);
                assert!(d.text.contains("nonexistent"), "{}", d.text);
                assert!(d.images.is_empty());
            }
            ToolOut::Deferred(_) => panic!("a browser action must not defer"),
        }
    }

    fn plan_of(v: Value) -> Result<Plan> {
        let b = Browser::at(PathBuf::from("firefox")).with_viewport(1280, 800);
        b.plan(&args(v).expect("arguments parse"))
    }

    #[test]
    fn a_call_is_refused_when_another_caller_moved_its_tab() {
        let b = Browser::at(PathBuf::from("firefox"));
        let read = Plan::Text { main: false };
        let nav = Plan::Navigate("http://a.test/".into());
        b.record_owner(true, Some("a"), "ctx", Some("http://a.test/"));
        assert!(b.check_owner(&read, Some("a"), "ctx").is_ok());
        b.record_owner(true, Some("b"), "ctx", Some("http://b.test/"));
        let refused = b
            .check_owner(&read, Some("a"), "ctx")
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("http://b.test/")
                && refused.contains("another script")
                && refused.contains("new_tab"),
            "{refused}"
        );
        // Navigating takes the tab over; no owner, the mover and a newcomer
        // are never refused; another tab is unaffected.
        assert!(b.check_owner(&nav, Some("a"), "ctx").is_ok());
        assert!(b.check_owner(&read, None, "ctx").is_ok());
        assert!(b.check_owner(&read, Some("b"), "ctx").is_ok());
        assert!(b.check_owner(&read, Some("c"), "ctx").is_ok());
        assert!(b.check_owner(&read, Some("a"), "other").is_ok());
        // A read that leaves the page where it was changes nothing.
        b.record_owner(false, Some("b"), "ctx", Some("http://b.test/"));
        assert!(b.check_owner(&read, Some("a"), "ctx").is_err());
        b.record_owner(true, Some("a"), "ctx", Some("http://a.test/"));
        assert!(b.check_owner(&read, Some("a"), "ctx").is_ok());
        // A click that moved the page counts as moving it.
        b.record_owner(false, None, "ctx", Some("http://m.test/"));
        let refused = b
            .check_owner(&read, Some("a"), "ctx")
            .unwrap_err()
            .to_string();
        assert!(refused.contains("a direct browser call"), "{refused}");
    }

    #[test]
    fn text_takes_a_main_filter_and_new_tab_is_session_wide() {
        assert!(matches!(
            plan_of(json!({ "action": "new_tab" })).unwrap(),
            Plan::NewTab
        ));
        assert!(plan_of(json!({ "action": "new_tab", "screenshot": true })).is_err());
        assert!(plan_of(json!({ "action": "new_tab", "timeout_ms": 5 })).is_err());
        assert!(plan_of(json!({ "action": "read_page", "filter": "main" })).is_err());
        assert!(plan_of(json!({ "action": "text", "filter": "viewport" })).is_err());
        assert!(plan_of(json!({ "action": "text", "wait_for": { "js": "window.x" } })).is_ok());
        assert!(
            plan_of(json!({ "action": "text", "wait_for": { "js": "a", "text": "b" } })).is_err()
        );
        assert!(plan_of(json!({ "action": "text", "owner": "script-1" })).is_ok());
    }

    #[test]
    fn set_viewport_takes_a_size_users_have_and_refuses_the_rest() {
        match plan_of(json!({ "action": "set_viewport", "viewport": "1920x1080" })).unwrap() {
            Plan::SetViewport(w, h) => assert_eq!((w, h), (1920, 1080)),
            other => panic!("{other:?}"),
        }
        let missing = plan_of(json!({ "action": "set_viewport" })).unwrap_err();
        assert!(missing.to_string().contains("viewport"), "{missing}");
        let garbled =
            plan_of(json!({ "action": "set_viewport", "viewport": "full hd" })).unwrap_err();
        assert!(garbled.to_string().contains("WIDTHxHEIGHT"), "{garbled}");
        for tiny_or_huge in ["100x800", "1280x100", "2001x1080", "1920x2001", "2560x1440"] {
            let err =
                plan_of(json!({ "action": "set_viewport", "viewport": tiny_or_huge })).unwrap_err();
            assert!(
                err.to_string().contains("out of range"),
                "{tiny_or_huge}: {err}"
            );
        }
    }

    #[test]
    fn a_changed_viewport_moves_the_default_scroll_point_and_the_description() {
        let b = Browser::at(PathBuf::from("firefox")).with_viewport(1280, 800);
        *b.viewport.lock().unwrap() = (1920, 1080);
        match b
            .plan(&args(json!({ "action": "scroll", "delta_y": 1 })).unwrap())
            .unwrap()
        {
            Plan::Scroll { x, y, .. } => assert_eq!((x, y), (960, 540)),
            other => panic!("{other:?}"),
        }
        assert!(
            b.definition()
                .description
                .contains("1920x1080 unless `set_viewport`")
        );
    }

    #[test]
    fn every_action_resolves_to_the_plan_it_names() {
        assert!(matches!(
            plan_of(json!({ "action": "navigate", "url": "x.com" })).unwrap(),
            Plan::Navigate(u) if u == "https://x.com"
        ));
        assert!(matches!(
            plan_of(json!({ "action": "back" })).unwrap(),
            Plan::Traverse(-1)
        ));
        assert!(matches!(
            plan_of(json!({ "action": "forward" })).unwrap(),
            Plan::Traverse(1)
        ));
        assert!(matches!(
            plan_of(json!({ "action": "reload" })).unwrap(),
            Plan::Reload
        ));
        assert!(matches!(
            plan_of(json!({ "action": "screenshot" })).unwrap(),
            Plan::Screenshot
        ));
        assert!(matches!(
            plan_of(json!({ "action": "move", "x": 1, "y": 2 })).unwrap(),
            Plan::Move {
                at: Target::Point { x: 1, y: 2 }
            }
        ));
        // A ref is the other kind of aim, and the preferred one.
        assert!(matches!(
            plan_of(json!({ "action": "move", "ref": "ref_3" })).unwrap(),
            Plan::Move { at: Target::Ref(r) } if r == "ref_3"
        ));
        // The whole page by default, because a ref click scrolls into view.
        assert!(matches!(
            plan_of(json!({ "action": "read_page" })).unwrap(),
            Plan::ReadPage(refs::Read {
                scope: refs::Scope::Page,
                ..
            })
        ));
        assert!(matches!(
            plan_of(json!({ "action": "read_page", "filter": "viewport" })).unwrap(),
            Plan::ReadPage(refs::Read {
                scope: refs::Scope::Viewport,
                ..
            })
        ));
        assert!(matches!(
            plan_of(json!({ "action": "read_page", "filter": "focused", "max_items": 7 })).unwrap(),
            Plan::ReadPage(refs::Read {
                scope: refs::Scope::Focused,
                max_items: 7,
                ..
            })
        ));
        assert!(matches!(
            plan_of(json!({ "action": "read_page", "root_ref": "ref_3", "max_items": 1 })).unwrap(),
            Plan::ReadPage(refs::Read { root_ref: Some(root), max_items: 1, .. }) if root == "ref_3"
        ));
        assert!(matches!(
            plan_of(json!({ "action": "read_page", "cursor": "snapshot:200", "max_items": 17 })).unwrap(),
            Plan::ReadPage(refs::Read { cursor: Some(cursor), max_items: 17, .. }) if cursor == "snapshot:200"
        ));
        for bad in [
            json!({ "action": "read_page", "max_items": 0 }),
            json!({ "action": "read_page", "max_items": 201 }),
            json!({ "action": "read_page", "cursor": "" }),
            json!({ "action": "read_page", "cursor": "next", "filter": "page" }),
            json!({ "action": "read_page", "cursor": "next", "root_ref": "ref_3" }),
            json!({ "action": "read_page", "filter": "focused", "root_ref": "ref_3" }),
            json!({ "action": "read_page", "root_ref": "not-a-ref" }),
        ] {
            assert!(plan_of(bad.clone()).is_err(), "accepted {bad}");
        }
        // `all` and `interactive` are what a model may well write for "the
        // whole page"; both mean the default rather than an error.
        for spelling in ["all", "interactive", "page"] {
            assert!(matches!(
                plan_of(json!({ "action": "read_page", "filter": spelling })).unwrap(),
                Plan::ReadPage(refs::Read {
                    scope: refs::Scope::Page,
                    ..
                })
            ));
        }
        assert!(matches!(
            plan_of(json!({ "action": "form_fill", "fields": [
                { "ref": "ref_0", "value": "ada" },
                { "ref": "ref_1", "value": true },
            ]})).unwrap(),
            Plan::FormFill(fields) if fields.len() == 2 && fields[0].0 == "ref_0"
        ));
        assert!(matches!(
            plan_of(json!({ "action": "scroll_to", "ref": "ref_1" })).unwrap(),
            Plan::ScrollTo(r) if r == "ref_1"
        ));
        assert!(matches!(
            plan_of(json!({ "action": "form_input", "ref": "ref_1", "value": true })).unwrap(),
            Plan::FormInput { value, .. } if value == serde_json::Value::Bool(true)
        ));
        assert!(matches!(
            plan_of(json!({ "action": "drag", "x": 1, "y": 2, "to_x": 3, "to_y": 4 })).unwrap(),
            Plan::Drag {
                x: 1,
                y: 2,
                to_x: 3,
                to_y: 4
            }
        ));
        assert!(matches!(
            plan_of(json!({ "action": "text" })).unwrap(),
            Plan::Text { main: false }
        ));
        assert!(matches!(
            plan_of(json!({ "action": "text", "filter": "main" })).unwrap(),
            Plan::Text { main: true }
        ));
        assert!(matches!(
            plan_of(json!({ "action": "console" })).unwrap(),
            Plan::Console
        ));
        assert!(matches!(
            plan_of(json!({ "action": "close" })).unwrap(),
            Plan::Close
        ));
        assert!(matches!(
            plan_of(json!({ "action": "eval", "script": "1+1" })).unwrap(),
            Plan::Eval(s) if s == "1+1"
        ));
        assert!(matches!(
            plan_of(json!({ "action": "type", "text": "hi", "ref": "ref_3" })).unwrap(),
            Plan::Type { text, reference: Some(reference) }
                if text == "hi" && reference == "ref_3"
        ));
    }

    #[test]
    fn a_click_resolves_its_button_and_says_what_it_did() {
        let cases = [
            (
                json!({ "action": "click", "x": 4, "y": 5 }),
                0u8,
                1u32,
                "clicked",
            ),
            (
                json!({ "action": "click", "x": 4, "y": 5, "button": "right" }),
                2,
                1,
                "right-clicked",
            ),
            (
                json!({ "action": "click", "x": 4, "y": 5, "count": 2 }),
                0,
                2,
                "left-clicked 2 times",
            ),
        ];
        for (input, want_button, want_count, want_verb) in cases {
            match plan_of(input.clone()).unwrap() {
                Plan::Click {
                    button,
                    count,
                    verb,
                    at,
                } => {
                    assert_eq!(button, want_button, "{input}");
                    assert_eq!(count, want_count, "{input}");
                    assert_eq!(verb, want_verb, "{input}");
                    assert_eq!(at, Target::Point { x: 4, y: 5 });
                }
                other => panic!("{input} planned {other:?}"),
            }
        }
    }

    /// A scroll has to happen over something scrollable, and the middle of the
    /// viewport is the page. The default follows the configured size.
    #[test]
    fn scrolling_defaults_to_the_centre_of_the_configured_viewport() {
        match plan_of(json!({ "action": "scroll", "delta_y": 300 })).unwrap() {
            Plan::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                assert_eq!((x, y), (640, 400));
                assert_eq!((delta_x, delta_y), (0, 300));
            }
            other => panic!("{other:?}"),
        }

        let narrow = Browser::at(PathBuf::from("firefox")).with_viewport(800, 600);
        match narrow
            .plan(&args(json!({ "action": "scroll", "delta_y": 1 })).unwrap())
            .unwrap()
        {
            Plan::Scroll { x, y, .. } => assert_eq!((x, y), (400, 300)),
            other => panic!("{other:?}"),
        }

        // An explicit point wins.
        match plan_of(json!({ "action": "scroll", "delta_y": 1, "x": 10, "y": 20 })).unwrap() {
            Plan::Scroll { x, y, .. } => assert_eq!((x, y), (10, 20)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_scroll_that_scrolls_nowhere_is_refused() {
        let err = plan_of(json!({ "action": "scroll" }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("delta_y"), "{err}");
        let err = plan_of(json!({ "action": "scroll", "delta_x": 0, "delta_y": 0 }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("delta_y"), "{err}");
    }

    /// Every one of these would otherwise be a payload of millions of actions,
    /// or a pointer held for an hour.
    #[test]
    fn absurd_amounts_of_work_are_refused_before_anything_starts() {
        let long = "x".repeat(TYPE_MAX + 1);
        let err = plan_of(json!({ "action": "type", "text": long }))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&TYPE_MAX.to_string()), "{err}");

        let err = plan_of(json!({ "action": "click", "x": 1, "y": 1, "count": 9_999_999 }))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&CLICK_MAX.to_string()), "{err}");

        // The boundary itself is allowed.
        assert!(plan_of(json!({ "action": "type", "text": "x".repeat(TYPE_MAX) })).is_ok());
        assert!(plan_of(json!({ "action": "click", "x": 1, "y": 1, "count": CLICK_MAX })).is_ok());
    }

    #[test]
    fn an_empty_or_enormous_form_fill_is_refused() {
        let err = plan_of(json!({ "action": "form_fill", "fields": [] }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("nothing to fill"), "{err}");

        let many: Vec<Value> = (0..FILL_MAX + 1)
            .map(|n| json!({ "ref": format!("ref_{n}"), "value": "x" }))
            .collect();
        let err = plan_of(json!({ "action": "form_fill", "fields": many }))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&FILL_MAX.to_string()), "{err}");
    }

    /// A field without a value, or with a stray key, is refused where it is
    /// written rather than half-applied in the page.
    #[test]
    fn a_malformed_field_is_refused_by_the_schema() {
        assert!(args(json!({ "action": "form_fill", "fields": [{ "ref": "ref_0" }] })).is_err());
        assert!(
            args(json!({ "action": "form_fill", "fields": [{ "ref": "ref_0", "val": 1 }] }))
                .is_err()
        );
    }

    #[test]
    fn typing_nothing_is_refused_rather_than_silently_doing_nothing() {
        let err = plan_of(json!({ "action": "type", "text": "" }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("nothing to type"), "{err}");
    }

    #[test]
    fn every_required_argument_is_named_when_it_is_missing() {
        for (call, wanted) in [
            (json!({ "action": "navigate" }), "`navigate` needs `url`"),
            (json!({ "action": "click", "y": 1 }), "`click` needs `x`"),
            (json!({ "action": "move" }), "`move` needs `x`"),
            (
                json!({ "action": "drag", "x": 1, "y": 2 }),
                "`drag` needs `to_x`",
            ),
            (
                json!({ "action": "drag", "x": 1, "y": 2, "to_x": 3 }),
                "`drag` needs `to_y`",
            ),
            (json!({ "action": "type" }), "`type` needs `text`"),
            (json!({ "action": "key" }), "`key` needs `keys`"),
            (json!({ "action": "eval" }), "`eval` needs `script`"),
        ] {
            let err = plan_of(call.clone()).unwrap_err().to_string();
            assert_eq!(err, wanted, "for {call}");
        }
    }

    #[test]
    fn a_button_that_is_not_a_button_is_refused_by_name() {
        let err = plan_of(json!({ "action": "click", "x": 1, "y": 1, "button": "wheel" }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("wheel") && err.contains("left"), "{err}");
    }

    #[test]
    fn an_unpressable_chord_is_refused_before_the_browser_sees_it() {
        let err = plan_of(json!({ "action": "key", "keys": "ctrl" }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("only modifiers"), "{err}");
    }

    /// Reading a page must not cost a screenshot, and changing one must not
    /// require asking for a second call to see it.
    #[test]
    fn only_actions_that_change_the_page_photograph_it() {
        let photographs = [
            json!({ "action": "navigate", "url": "x.com" }),
            json!({ "action": "click", "x": 1, "y": 1 }),
            json!({ "action": "type", "text": "x" }),
            json!({ "action": "key", "keys": "Enter" }),
            json!({ "action": "scroll", "delta_y": 1 }),
            json!({ "action": "screenshot" }),
            json!({ "action": "back" }),
            json!({ "action": "reload" }),
            json!({ "action": "drag", "x": 1, "y": 1, "to_x": 2, "to_y": 2 }),
            json!({ "action": "move", "x": 1, "y": 1 }),
        ];
        for call in photographs {
            assert!(plan_of(call.clone()).unwrap().photographs(), "{call}");
        }
        for call in [
            json!({ "action": "text" }),
            json!({ "action": "eval", "script": "1" }),
            json!({ "action": "console" }),
            json!({ "action": "close" }),
        ] {
            assert!(!plan_of(call.clone()).unwrap().photographs(), "{call}");
        }
    }

    /// The settle is what stops the model reading a pre-click screenshot as a
    /// click that did nothing. Only input needs it; a completed navigation
    /// does not.
    #[test]
    fn only_input_waits_for_the_page_to_react() {
        for call in [
            json!({ "action": "click", "x": 1, "y": 1 }),
            json!({ "action": "type", "text": "x" }),
            json!({ "action": "key", "keys": "Enter" }),
            json!({ "action": "scroll", "delta_y": 1 }),
            json!({ "action": "drag", "x": 1, "y": 1, "to_x": 2, "to_y": 2 }),
            json!({ "action": "move", "x": 1, "y": 1 }),
            json!({ "action": "tab", "index": 0 }),
        ] {
            assert!(plan_of(call.clone()).unwrap().settles(), "{call}");
        }
        for call in [
            json!({ "action": "navigate", "url": "x.com" }),
            json!({ "action": "back" }),
            json!({ "action": "forward" }),
            json!({ "action": "reload" }),
            json!({ "action": "screenshot" }),
            json!({ "action": "text" }),
            json!({ "action": "console" }),
        ] {
            assert!(!plan_of(call.clone()).unwrap().settles(), "{call}");
        }
    }

    /// Arguments are resolved before anything is launched. The binary here does
    /// not exist, so a launch would be the error if the order were wrong.
    #[tokio::test]
    async fn a_malformed_call_is_refused_without_starting_a_browser() {
        let b = Browser::at(PathBuf::from("/nonexistent/firefox"));
        let out = b
            .act(
                args(json!({ "action": "click", "x": 5 })).unwrap(),
                Path::new("."),
            )
            .await;
        assert_eq!(out.unwrap_err().to_string(), "`click` needs `y`");
    }

    #[tokio::test]
    async fn global_tabs_rejects_forced_screenshots_before_starting_a_browser() {
        let browser = Browser::at(PathBuf::from("/nonexistent/firefox"));
        let error = browser
            .act(
                args(json!({ "action": "tabs", "screenshot": true })).unwrap(),
                Path::new("."),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not accept `screenshot: true`"),
            "{error:#}"
        );
        assert!(browser.live.lock().await.is_none());
        assert!(
            browser
                .plan(&args(json!({ "action": "tabs", "screenshot": false })).unwrap())
                .is_ok()
        );
        assert!(
            browser.definition().parameters["properties"]["screenshot"]["description"]
                .as_str()
                .unwrap()
                .contains("tabs rejects true")
        );
    }

    /// A named binary is resolved through PATH when it is a bare name, taken as
    /// given when it is a path, and refused loudly when it is neither.
    #[test]
    fn a_named_binary_is_resolved_or_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let nightly = dir.path().join("firefox-nightly");
        std::fs::write(&nightly, "").unwrap();

        // A path is taken as given, even one that does not exist: the launch
        // will say so, with the path in the message.
        let named = match Browser::named(PathBuf::from("/opt/firefox/firefox")) {
            Ok(b) => b,
            Err(e) => panic!("{e}"),
        };
        assert_eq!(named.config.binary, PathBuf::from("/opt/firefox/firefox"));
        // And a bare name that *is* on PATH resolves to the file.
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(find_binary(&path), Some(nightly.clone()));

        // A bare name that is not on PATH is an error here, not a mystery
        // later.
        let err = match Browser::named(PathBuf::from("firefox-does-not-exist")) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("resolved a binary that is not there"),
        };
        assert!(err.contains("firefox-does-not-exist"), "{err}");
        assert!(err.contains("PATH"), "{err}");
    }

    #[test]
    fn a_binary_is_found_on_a_path_in_preference_order() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("firefox-esr"), "").unwrap();
        std::fs::write(second.join("firefox"), "").unwrap();

        let path = std::env::join_paths([&first, &second]).unwrap();
        // `firefox` wins even though `firefox-esr` comes first on the path:
        // the preference is over names, not directories.
        assert_eq!(find_binary(&path), Some(second.join("firefox")));

        let only_esr = std::env::join_paths([&first]).unwrap();
        assert_eq!(find_binary(&only_esr), Some(first.join("firefox-esr")));

        let empty = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(find_binary(&empty), None);
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            cwd: PathBuf::from("."),
        }
    }

    async fn test_broker_with_handle() -> (Arc<SecretBroker>, String) {
        let vault = Arc::new(bruh_secrets::MemoryVault::new("bw"));
        vault.insert_login(
            "gh",
            "GitHub",
            ["https://github.com"],
            "alice@example.com",
            "gh_pw_999",
            Some("123456"),
        );
        let hub = Arc::new(bruh_secrets::VaultHub::new());
        hub.register(vault);
        let broker = Arc::new(SecretBroker::new(hub));
        let listed = broker
            .list(None, &bruh_secrets::ListFilter::default())
            .await
            .unwrap();
        let pw = listed.items[0].fields["password"].clone();
        (broker, pw)
    }

    #[tokio::test]
    async fn secrets_builder_fork_and_agent_binding() {
        let (broker, _pw) = test_broker_with_handle().await;
        let root = Browser::at(PathBuf::from("firefox")).with_secrets(broker.clone());
        assert_eq!(root.secrets.as_ref().unwrap().1, "root");

        let custom = Browser::at(PathBuf::from("firefox"))
            .with_secrets_for_agent(broker.clone(), "custom_agent");
        assert_eq!(custom.secrets.as_ref().unwrap().1, "custom_agent");

        let forked = custom.fork();
        assert_eq!(forked.secrets.as_ref().unwrap().1, "custom_agent");
        assert!(Arc::ptr_eq(&forked.secrets.as_ref().unwrap().0, &broker));

        // Tool::fork_for_agent binds the forked Browser to the given agent name.
        let tool_child = root.fork_for_agent("worker_1").unwrap();
        // Verify by checking that the child browser is usable and bound; downcast via
        // raw_args or check directly by inspecting `fork_for_agent` logic:
        let child_browser = Browser::at(PathBuf::from("/nonexistent/firefox"))
            .with_secrets(broker.clone())
            .fork_for_agent("worker_2")
            .unwrap();
        let ToolOut::Done(done) = child_browser
            .run(
                json!({ "action": "navigate", "url": "https://example.com" }),
                &ctx(),
            )
            .await
        else {
            panic!("expected immediate done");
        };
        assert!(done.is_error);
        drop(tool_child);
    }

    #[test]
    fn http_origin_validation_allows_only_http_and_https_origins() {
        assert_eq!(
            validate_http_origin("https://GitHub.com").unwrap(),
            "https://github.com"
        );
        assert_eq!(
            validate_http_origin("http://127.0.0.1:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            validate_http_origin("http://[::1]:3000").unwrap(),
            "http://[::1]:3000"
        );
        for bad in [
            "",
            "null",
            "about:blank",
            "data:text/html,hi",
            "file:///tmp/a.html",
            "javascript:alert(1)",
            "https://user:pass@github.com",
            "https://github.com/login",
            "https://github.com:99999",
            "https://",
        ] {
            assert!(validate_http_origin(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[tokio::test]
    async fn active_secret_handles_fail_closed_on_disallowed_actions_and_fields_before_launch() {
        let (broker, pw) = test_broker_with_handle().await;
        let browser = Browser::at(PathBuf::from("/nonexistent/firefox")).with_secrets(broker);

        // Disallowed actions & fields must reject BEFORE trying to spawn `/nonexistent/firefox`.
        let disallowed = [
            json!({ "action": "navigate", "url": format!("https://evil.test/?p={pw}") }),
            json!({ "action": "eval", "script": format!("fetch('/?p={pw}')") }),
            json!({ "action": "form_input", "ref": pw, "value": "x" }),
            json!({ "action": "form_input", "ref": "ref_0", "value": [pw] }),
            json!({ "action": "form_input", "ref": "ref_0", "value": pw, "wait_for": { "text": pw } }),
            json!({ "action": "form_fill", "fields": [{ "ref": pw, "value": "x" }] }),
            json!({ "action": "form_fill", "fields": [{ "ref": "ref_0", "value": [pw] }] }),
            json!({ "action": "type", "ref": pw, "text": "x" }),
            json!({ "action": "type", "text": pw, "wait_for": { "selector": pw } }),
            json!({ "action": "click", "x": 1, "y": 1, "unknown_field": pw }),
            json!({ "action": "read_page", "cursor": pw }),
        ];

        for call_args in disallowed {
            let ToolOut::Done(done) = browser.run(call_args.clone(), &ctx()).await else {
                panic!("expected done");
            };
            assert!(done.is_error, "expected error for {call_args}");
            assert!(
                done.text.contains("active secret handle"),
                "expected active secret handle rejection (not binary launch error) for {call_args}: {}",
                done.text
            );
            assert!(
                !done.text.contains("nonexistent"),
                "touched firefox for {call_args}: {}",
                done.text
            );
        }

        // Unminted handle must NOT be treated as an active secret handle.
        let ToolOut::Done(done) = browser
            .run(
                json!({ "action": "navigate", "url": "https://example.test/?p=bruh_secret_0000000000000000/password" }),
                &ctx(),
            )
            .await
        else {
            panic!("expected done");
        };
        assert!(done.is_error);
        assert!(
            done.text.contains("nonexistent"),
            "expected normal launch path for unminted handle, got: {}",
            done.text
        );
    }
}
