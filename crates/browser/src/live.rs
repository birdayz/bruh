//! The browser, shown to a human while the agent drives it (RFC 0026).
//!
//! A frontend attaches a [`BrowserCatalog`] to the root browser before its
//! registry is shared; every agent's fork registers itself under the agent's
//! name. Through a [`LiveBrowser`] a viewer can then:
//!
//! - **watch** — native tab video over WebRTC from Firefox's own media stack,
//!   or JPEG frames when WebRTC cannot connect. Neither launches Firefox,
//!   writes a screenshot file, or touches what the model was last shown.
//! - **take control** — agent browser actions are refused, not queued, until
//!   control returns; the human's pointer, keys, wheel and navigation go
//!   straight to the page.
//! - **hand back what happened** — a page recorder and the viewer's own
//!   commands produce a trace of steps a model can reproduce from, delivered
//!   with the human's next message in a `<bruh-browser-activity>` block.
//!
//! Nothing here knows about HTTP, a web page or a terminal: it is the seam an
//! MCP server could expose as readily as `bruh web` does.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, watch};

use crate::{Browser, bidi};

/// The channel the page recorder reports on.
const RECORDER_CHANNEL: &str = "bruh-recorder";
/// Its sandbox: the page cannot see, call or replace it.
pub(crate) const RECORDER_SANDBOX: &str = "bruh-recorder";
const RECORDER: &str = include_str!("live/recorder.js");
const WEBRTC: &str = include_str!("live/webrtc.js");
const FRAME_WHEEL: &str = include_str!("live/wheel.js");
pub(crate) const WHEEL_END: &str = "globalThis.__bruhWheelEnd?.()";

pub(crate) fn chain_wheel(x: i64, y: i64, dx: i64, dy: i64) -> String {
    format!("({FRAME_WHEEL})({x},{y},{dx},{dy})")
}

/// Events beyond the session's own that the viewer follows. Each is
/// subscribed separately: an older Firefox without one still has the rest.
/// A navigation has arrived once its document is committed, long before a
/// slow image lets `load` fire; `load` stays for a Firefox without it.
const VIEWER_EVENTS: [&str; 6] = [
    "script.message",
    "browsingContext.navigationCommitted",
    "browsingContext.load",
    "browsingContext.fragmentNavigated",
    "browsingContext.historyUpdated",
    "browsingContext.navigationFailed",
];

/// Open streams per browser. A viewer reconnecting without stopping its last
/// stream must not accumulate captures; the oldest gives way.
const MAX_STREAMS: usize = 4;

/// How long taking control waits for an agent action already in flight.
/// Longer than any ordinary action; a 60-second page load is not worth the
/// wait, and nothing new starts meanwhile.
const TAKE_WAIT: Duration = Duration::from_secs(5);

/// A recording is a repro, not a keylogger: bounded in steps and in what any
/// one step may say.
const MAX_STEPS: usize = 400;
pub(crate) const VALUE_MAX: usize = 200;
/// An address is kept whole up to this long: a SAML redirect or a `data:` URL
/// is not worth the steps it would push out of the handback.
pub(crate) const URL_MAX: usize = 2000;

/// How long a status or a handback waits for a launch holding the session:
/// the launch is reported once it finishes, not waited for.
const LAUNCH_WAIT: Duration = Duration::from_millis(300);

/// How long a navigation the human started waits to hear where it arrived.
/// Past it, an arrival in that tab is the page's own.
const ARRIVAL_WAIT: Duration = Duration::from_secs(30);

/// How soon after a tab arrives somewhere a new address is still the same
/// arrival: a redirect, or the page settling its address.
const SETTLING: Duration = Duration::from_secs(1);

/// What a step whose load began and then failed says.
const LOAD_FAILED: &str = "the page did not load";
/// A page in an error loop must not fill the trace with its console.
const MAX_DIAGNOSTICS: usize = 20;
/// How many steps the human sees listed on their message; the model gets them
/// all, within [`BLOCK_MAX`].
const SUMMARY_STEPS: usize = 50;
/// The block handed to the model, in bytes: a long session's steps, not a
/// context window's worth of them.
const BLOCK_MAX: usize = 48 * 1024;

/// What precedes the activity block in a prompt, and what follows it.
const ACTIVITY_OPEN: &str = "\n\n<bruh-browser-activity>\n";
const ACTIVITY_CLOSE: &str = "\n</bruh-browser-activity>\n";
const ACTIVITY_RETURNED: &str = "The user took control of your browser and did the above. They have handed it back: the browser is as they left it, and yours to drive again.";
const ACTIVITY_HELD: &str = "The user has taken control of your browser and did the above. They still hold it: browser actions are refused until they hand it back.";
const ACTIVITY_MARKED: &str =
    "The user watched your browser and marked the above moments while you drove it.";
const ACTIVITY_NOTE: &str = "Steps are oldest first, `t` in milliseconds since recording began. Use them to understand or reproduce what the user showed you. Values of sensitive fields were not recorded, and steps taken in private mode are missing.";

// ------------------------------------------------------------------ catalog

/// Every browser of one conversation, by the agent that owns it.
///
/// Holds browsers weakly: an agent deleted is a browser dropped, and its
/// Firefox goes with it whether or not a viewer was looking.
#[derive(Clone)]
pub struct BrowserCatalog {
    inner: Arc<CatalogInner>,
}

struct CatalogInner {
    browsers: Mutex<Vec<(String, Weak<Browser>)>>,
    revision: watch::Sender<u64>,
    /// Viewers may stream natively, which needs Firefox's chrome context
    /// scriptable. A frames-only catalog (the terminal's) keeps it closed.
    streams: bool,
}

impl Default for BrowserCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for BrowserCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<String> = self.lock().iter().map(|(name, _)| name.clone()).collect();
        f.debug_struct("BrowserCatalog")
            .field("agents", &names)
            .finish()
    }
}

impl BrowserCatalog {
    pub fn new() -> Self {
        Self::with_streams(true)
    }

    /// A catalog whose viewers only take frames: its browsers are watched,
    /// controlled and recorded like any other, but launch without the chrome
    /// access native streaming needs, so `start_stream` is refused.
    pub fn frames_only() -> Self {
        Self::with_streams(false)
    }

    fn with_streams(streams: bool) -> Self {
        BrowserCatalog {
            inner: Arc::new(CatalogInner {
                browsers: Mutex::new(Vec::new()),
                revision: watch::channel(0).0,
                streams,
            }),
        }
    }

    /// Name a browser. A name is listed where it was first registered, so the
    /// root registered first is listed first.
    ///
    /// A name may be registered again while its earlier browser lives: agents
    /// fork their tools before they are admitted, so two concurrent creates of
    /// one name both register, and the loser drops its fork. The name stands
    /// for its newest live browser, which is the installed one again then.
    pub fn register(&self, agent: &str, browser: &Arc<Browser>) {
        {
            let mut browsers = self.lock();
            browsers.retain(|(_, b)| b.strong_count() > 0);
            browsers.push((agent.to_string(), Arc::downgrade(browser)));
        }
        self.changed();
    }

    /// Bumped whenever anything a status reports may have changed.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.inner.revision.subscribe()
    }

    pub(crate) fn changed(&self) {
        self.inner.revision.send_modify(|r| *r = r.wrapping_add(1));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(String, Weak<Browser>)>> {
        self.inner
            .browsers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, agent: &str) -> Option<LiveBrowser> {
        newest(&self.lock(), agent)
    }

    /// The live ones, one per name, in the order names were first registered.
    pub fn browsers(&self) -> Vec<LiveBrowser> {
        let browsers = self.lock();
        let mut names: Vec<&str> = Vec::new();
        for (name, _) in browsers.iter() {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
        names
            .into_iter()
            .filter_map(|name| newest(&browsers, name))
            .collect()
    }

    pub async fn statuses(&self) -> Vec<Status> {
        let mut out = Vec::new();
        for browser in self.browsers() {
            out.push(browser.status().await);
        }
        out
    }

    /// Everything recorded in `agent`'s browser and not yet handed over, now
    /// handed over. Recording continues if the human still holds control.
    pub async fn take_activity(&self, agent: &str) -> Option<Activity> {
        self.get(agent)?.take_activity().await
    }

    /// Put taken steps back, ahead of any recorded since: the message they
    /// were going with was refused.
    pub fn restore_activity(&self, activity: Activity) {
        if let Some(browser) = self.get(&activity.agent) {
            browser.browser.shared.restore(activity);
        }
    }
}

/// The newest live browser registered under `agent`.
fn newest(browsers: &[(String, Weak<Browser>)], agent: &str) -> Option<LiveBrowser> {
    browsers
        .iter()
        .rev()
        .filter(|(name, _)| name == agent)
        .find_map(|(name, browser)| {
            Some(LiveBrowser {
                agent: name.clone(),
                browser: browser.upgrade()?,
            })
        })
}

// --------------------------------------------------------------- per browser

/// What a browser shares with its viewers, beyond the tool's own state.
pub(crate) struct Shared {
    catalog: Option<BrowserCatalog>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    human: bool,
    /// Steps are being recorded: a human holds control and no agent action
    /// that started before they took it is still running. Until then what
    /// the page does may be the agent's, and is not the human's repro.
    recording: bool,
    private: bool,
    /// Reports dropped in private mode since it was last turned on.
    unrecorded: usize,
    trace: Trace,
    /// Open stream ids, oldest first. Reset with each launch.
    streams: VecDeque<String>,
    /// Firefox's chrome context, probed once per launch: `None` unprobed,
    /// `Some(None)` unavailable.
    chrome: Option<Option<String>>,
    /// The tab human input last focused.
    focused: Option<String>,
    /// The press human input is in the middle of, and where it went.
    captured: Option<Captured>,
    /// A tab to show the human: one a page opened while they held control,
    /// or, once that closed, the tab that opened it.
    follow: Option<String>,
    /// The tab a page opened for the human, and the tab that opened it.
    popup: Option<(String, String)>,
    /// Navigations Firefox said failed before any step knew its id: its event
    /// can be read before its reply to the command that began it. The last
    /// few only.
    failed_navigations: VecDeque<String>,
}

impl Shared {
    pub(crate) fn new(catalog: Option<BrowserCatalog>) -> Shared {
        Shared {
            catalog,
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn changed(&self) {
        if let Some(catalog) = &self.catalog {
            catalog.changed();
        }
    }

    /// Whether a frontend can show this browser: it has a catalog. Every
    /// browser `bruh web` registers is watchable, watched at the moment or not.
    pub(crate) fn watchable(&self) -> bool {
        self.catalog.is_some()
    }

    /// Whether viewers may stream natively: a watchable browser whose
    /// catalog is not frames-only.
    pub(crate) fn streams(&self) -> bool {
        self.catalog.as_ref().is_some_and(|c| c.inner.streams)
    }

    /// Why an agent action may not run now, if it may not.
    pub(crate) fn refusal(&self) -> Option<&'static str> {
        self.lock().human.then_some(
            "the user has taken control of this browser, so browser actions are paused. \
             Do not retry or work around it: wait until they hand control back. Their next message \
             will include what they did in the browser.",
        )
    }

    /// A new Firefox: nothing per-process survives it.
    pub(crate) fn launched(&self) {
        let mut state = self.lock();
        state.streams.clear();
        state.chrome = None;
        state.focused = None;
        state.captured = None;
        state.follow = None;
        state.popup = None;
    }

    /// A page opened `tab` from `opener`. A browser brings such a window
    /// forward, and a human who clicked "Pay" and saw nothing happen would
    /// click again; the agent is told of new tabs, and chooses.
    fn opened(&self, tab: &str, opener: &str) {
        let mut state = self.lock();
        if state.human {
            state.follow = Some(tab.to_string());
            state.popup = Some((tab.to_string(), opener.to_string()));
        }
    }

    /// `tab` is gone. The window a page opened for the human closing (a
    /// payment done, a sign-in finished) leaves them where they came from.
    fn closed(&self, tab: &str) {
        let mut state = self.lock();
        if state.follow.as_deref() == Some(tab) {
            state.follow = None;
        }
        if state.captured.as_ref().is_some_and(|c| c.tab == tab) {
            state.captured = None;
        }
        if let Some((_, opener)) = state.popup.take_if(|(popup, _)| popup == tab)
            && state.human
        {
            state.follow = Some(opener);
        }
    }

    /// The host of `url` when it is on another site than any tab is on;
    /// `None` for the sites the human is on, or what cannot be placed.
    fn elsewhere(&self, url: &str) -> Option<String> {
        let host = host_of(url)?;
        let site = site_of(&host);
        let state = self.lock();
        let theirs = state.trace.urls.is_empty()
            || state
                .trace
                .urls
                .values()
                .filter_map(|url| host_of(url))
                .any(|tab| site_of(&tab) == site);
        (!theirs).then_some(host)
    }

    /// Where a console error comes from, when that is another site: the
    /// first address it names, or the script that threw it.
    fn console_elsewhere(&self, params: &Value) -> Option<String> {
        let text = params["text"].as_str().unwrap_or_default();
        let named = ["http://", "https://"]
            .into_iter()
            .filter_map(|scheme| text.find(scheme))
            .min()
            .map(|at| &text[at..]);
        let thrown = params["stackTrace"]["callFrames"][0]["url"].as_str();
        [named, thrown]
            .into_iter()
            .flatten()
            .find_map(|url| self.elsewhere(url))
    }

    /// A failure on another site: counted in the one step that says what
    /// failed elsewhere, not a step of its own. A page's own API on another
    /// domain still shows by name; telemetry from ten hosts does not bury
    /// what the human did.
    fn record_elsewhere(&self, host: &str, example: &str) {
        let mut state = self.lock();
        if !admit(&mut state, false) {
            return;
        }
        // One step, told where the latest failure came: after what the human
        // did that caused it, not before.
        let trace = &mut state.trace;
        let mut step = match trace
            .steps
            .iter()
            .rposition(|step| step.kind == "elsewhere")
        {
            Some(at) => trace.steps.remove(at),
            None => Step::new("elsewhere", String::new(), []),
        };
        count_elsewhere(&mut step, host, example);
        trace.push(step);
        state.trace.taken = true;
        drop(state);
        self.changed();
    }

    /// Whether recording accepted the step: a human in control, private mode
    /// off. The trace may still merge it into the step before.
    fn record(&self, step: Step) -> bool {
        let mut state = self.lock();
        if !admit(&mut state, true) {
            return false;
        }
        let before = state.trace.len();
        state.trace.push(step);
        // Only a human in control is recorded.
        state.trace.taken = true;
        let after = state.trace.len();
        drop(state);
        if before != after {
            self.changed();
        }
        true
    }

    fn restore(&self, activity: Activity) {
        let mut state = self.lock();
        let mut steps = activity.steps;
        steps.append(&mut state.trace.steps);
        state.trace.steps = steps;
        state.trace.omitted += activity.omitted;
        state.trace.started = state.trace.started.or(activity.started);
        // Steps of a takeover are still a takeover's when they come back.
        state.trace.taken |= activity.taken;
        state.trace.bound();
        // The allowance for diagnostics counts what is held again.
        state.trace.diagnostics = state
            .trace
            .steps
            .iter()
            .filter(|step| allowanced(&step.kind))
            .count();
        drop(state);
        self.changed();
    }
}

/// The steps a human took, merged as a human would tell them.
#[derive(Default)]
struct Trace {
    steps: Vec<Step>,
    /// Dropped for want of room.
    omitted: usize,
    started: Option<Instant>,
    /// Some of these steps were recorded while a human held control, as
    /// opposed to only moments marked while the agent drove.
    taken: bool,
    /// Where each tab was last reported to be, so a commit or load that merely
    /// confirms a step already recorded is not reported twice.
    urls: HashMap<String, String>,
    diagnostics: usize,
}

impl Trace {
    fn len(&self) -> usize {
        self.steps.len() + self.omitted
    }

    /// Start the recording's clock, if it has not started.
    fn start(&mut self) {
        self.started.get_or_insert_with(Instant::now);
    }

    /// Milliseconds since the recording's clock started, starting it.
    fn elapsed(&mut self) -> u64 {
        self.start();
        self.started.map_or(0, |at| at.elapsed().as_millis() as u64)
    }

    /// The latest step a person would tell, past the diagnostics that land
    /// around it: what failed as a page arrived does not come between the
    /// arrival and its redirect, nor between bursts of typing.
    fn last_told_at(&self) -> Option<usize> {
        self.steps.iter().rposition(|step| !diagnostic(&step.kind))
    }

    fn last_told(&self) -> Option<&Step> {
        self.last_told_at().map(|at| &self.steps[at])
    }

    fn last_told_mut(&mut self) -> Option<&mut Step> {
        self.last_told_at().map(|at| &mut self.steps[at])
    }

    fn push(&mut self, mut step: Step) {
        step.t = self.elapsed();
        // A page that jumps to an anchor or restores its scroll position on
        // arrival scrolled itself; the human did not.
        if step.kind == "scroll"
            && self.last_told().is_some_and(|last| {
                matches!(
                    last.kind.as_str(),
                    "navigate" | "navigation" | "back" | "forward" | "reload" | "new_tab" | "tab"
                ) && step.context.is_some()
                    && last.context == step.context
                    && step.t.saturating_sub(last.t) < 1000
            })
        {
            return;
        }
        if let Some(at) = self.last_told_at() {
            let last = &self.steps[at];
            // A field typed into in bursts is one edit; a page scrolled in
            // flicks came to rest once. Two fields described alike are still
            // two fields: the selector and the frame tell them apart. The
            // edit is told where it now is, after what came between.
            if matches!(step.kind.as_str(), "input" | "scroll")
                && last.kind == step.kind
                && last.details.get("target") == step.details.get("target")
                && last.details.get("selector") == step.details.get("selector")
                && last.context == step.context
            {
                self.steps.remove(at);
                self.steps.push(step);
                return;
            }
        }
        if step.kind == "dblclick" {
            // The browser also reports both clicks of a double click, and
            // what failed on a click may land between them.
            for _ in 0..2 {
                if let Some(at) = self.last_told_at()
                    && self.steps[at].kind == "click"
                    && self.steps[at].details.get("target") == step.details.get("target")
                    && step.t.saturating_sub(self.steps[at].t) < 800
                {
                    self.steps.remove(at);
                }
            }
        }
        if allowanced(&step.kind) {
            if self.diagnostics >= MAX_DIAGNOSTICS {
                self.omitted += 1;
                return;
            }
            self.diagnostics += 1;
        }
        self.steps.push(step);
        self.bound();
    }

    fn bound(&mut self) {
        if self.steps.len() > MAX_STEPS {
            let over = self.steps.len() - MAX_STEPS;
            // The start explains how they got there, the end what they showed;
            // the middle is what goes.
            let keep_head = MAX_STEPS / 4;
            self.steps.drain(keep_head..keep_head + over);
            self.omitted += over;
        }
    }

    /// The tab's latest navigation, while it has not arrived: the human may
    /// act on the new page before the browser says so, so steps can come
    /// between. One the
    /// browser refused or failed (`failed`), or that has waited
    /// [`ARRIVAL_WAIT`], waits no more.
    fn waiting(&mut self, tab: &str) -> Option<&mut Step> {
        let now = self.started.map_or(0, |at| at.elapsed().as_millis() as u64);
        self.steps
            .iter_mut()
            .rev()
            .filter(|step| step.context.as_deref().is_none_or(|context| context == tab))
            .find(|step| {
                matches!(
                    step.kind.as_str(),
                    "navigate" | "back" | "forward" | "reload" | "new_tab" | "navigation"
                )
            })
            .filter(|step| {
                step.kind != "navigation"
                    && step.details.get("arrived").is_none()
                    && step.details.get("failed").is_none()
                    && now.saturating_sub(step.t) < ARRIVAL_WAIT.as_millis() as u64
            })
    }

    /// Whether the last step, in `tab`, arrived somewhere less than
    /// [`SETTLING`] ago.
    fn landed_within(&self, tab: &str, now: u64) -> bool {
        self.last_told().is_some_and(|last| {
            last.context.as_deref() == Some(tab)
                && match last.kind.as_str() {
                    "navigation" => Some(last.t),
                    _ => last.landed,
                }
                .is_some_and(|landed| now.saturating_sub(landed) < SETTLING.as_millis() as u64)
        })
    }

    /// Where a tab is, as later reports are compared with it: clipped as they
    /// are. The address it was at before, if known.
    fn place(&mut self, tab: &str, url: &str) -> Option<String> {
        self.urls.insert(tab.to_string(), clip(url, URL_MAX))
    }

    /// A tab arrived somewhere. Folded into the step that caused it when
    /// there is one, so "went back" says where it went.
    ///
    /// `confirmed` is the browser saying a navigation finished. A page's own
    /// report only says where it is, and the page reporting may be the one
    /// being left: it counts only when the address changed.
    fn navigated(&mut self, tab: &str, url: &str, confirmed: bool) -> Option<Step> {
        let url = &clip(url, URL_MAX);
        let now = self.started.map_or(0, |at| at.elapsed().as_millis() as u64);
        if !confirmed && self.urls.get(tab).is_some_and(|known| known == url) {
            return None;
        }
        // Firefox's own page for one it could not load: the request's
        // failure is told already. A step waiting to arrive failed.
        if let Some(reason) = error_page(url) {
            self.place(tab, url);
            if confirmed && let Some(waiting) = self.waiting(tab) {
                waiting.details.insert("failed".into(), json!(reason));
            }
            return None;
        }
        // Just after the browser said where the tab arrived, a page's own
        // word may come from the page that was left: it is not where the tab
        // is, nor a step.
        if !confirmed && self.landed_within(tab, now) {
            return None;
        }
        let previous = self.place(tab, url);
        if !confirmed && previous.is_none() {
            // The first word of a tab nobody had placed yet is a baseline.
            return None;
        }
        if let Some(waiting) = self.waiting(tab) {
            // Only the browser says where a step arrived. The page being left
            // may still report an address of its own on the way out; that is
            // not a step, and the browser's word follows.
            if confirmed {
                waiting.details.insert("arrived".into(), json!(url));
                waiting.landed = Some(now);
            }
            return None;
        }
        if previous.as_deref() == Some(url) {
            return None;
        }
        // A redirect, or a page settling its address as it lands: the same
        // arrival, told once, as where it ended up. Only the browser's word.
        if confirmed
            && self.landed_within(tab, now)
            && let Some(last) = self.last_told_mut()
        {
            if last.kind == "navigation" {
                last.summary = format!("Page navigated to {url}");
                last.details.insert("url".into(), json!(url));
            } else {
                last.details.insert("arrived".into(), json!(url));
            }
            return None;
        }
        Some(
            Step::new(
                "navigation",
                format!("Page navigated to {url}"),
                [("url", json!(url))],
            )
            .within(tab),
        )
    }
}

/// One thing the human did, or the page did in front of them.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Step {
    /// Milliseconds since recording began.
    pub t: u64,
    pub kind: String,
    /// One line, as a person would say it.
    pub summary: String,
    /// What a reproduction needs: target, selector, value, url, key, point.
    #[serde(flatten)]
    pub details: Map<String, Value>,
    /// The browsing context it happened in, for merging; not for the model,
    /// which addresses tabs by index.
    #[serde(skip)]
    context: Option<String>,
    /// The browser's id for the navigation a viewer command started, so a
    /// failure it reports later finds this step and no other.
    #[serde(skip)]
    navigation: Option<String>,
    /// When a navigation the human started was heard to arrive.
    #[serde(skip)]
    landed: Option<u64>,
}

impl Step {
    fn new<'a>(
        kind: &str,
        summary: String,
        details: impl IntoIterator<Item = (&'a str, Value)>,
    ) -> Step {
        Step {
            t: 0,
            kind: kind.to_string(),
            summary,
            details: details
                .into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            context: None,
            navigation: None,
            landed: None,
        }
    }

    fn within(mut self, context: &str) -> Step {
        self.context = Some(context.to_string());
        self
    }
}

/// Steps handed over with a message.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Activity {
    pub agent: String,
    pub url: String,
    pub title: String,
    pub viewport: String,
    pub steps: Vec<Step>,
    /// Steps recorded but dropped for room.
    pub omitted: usize,
    /// The human still held control when the steps were handed over.
    pub held: bool,
    /// Some steps were recorded while the human held control; otherwise they
    /// only marked moments while the agent drove.
    pub taken: bool,
    #[serde(skip)]
    started: Option<Instant>,
}

impl Activity {
    pub fn total(&self) -> usize {
        self.steps.len() + self.omitted
    }

    /// The block appended to the human's message: data the model can read
    /// exactly, followed by one line saying what it is. Bounded: past
    /// [`BLOCK_MAX`] bytes, steps go from the middle, as when recording.
    pub fn prompt_block(&self) -> String {
        let mut steps = self.steps.clone();
        let mut omitted = self.omitted;
        loop {
            let json = serde_json::to_string(&json!({
                "agent": self.agent,
                "url": self.url,
                "title": self.title,
                "viewport": self.viewport,
                "steps": steps,
                "total": steps.len() + omitted,
                "omitted": omitted,
            }))
            .unwrap_or_default();
            if json.len() <= BLOCK_MAX || steps.len() <= 2 {
                let control = if self.held {
                    ACTIVITY_HELD
                } else if self.taken {
                    ACTIVITY_RETURNED
                } else {
                    ACTIVITY_MARKED
                };
                return format!("{ACTIVITY_OPEN}{json}{ACTIVITY_CLOSE}{control} {ACTIVITY_NOTE}");
            }
            let drop = (steps.len() / 8).max(1);
            let middle = steps.len() / 2 - drop / 2;
            steps.drain(middle..middle + drop);
            omitted += drop;
        }
    }
}

/// An activity block, as a human reads it on their own message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivitySummary {
    pub agent: String,
    /// One line per step, the first [`SUMMARY_STEPS`].
    pub steps: Vec<String>,
    pub total: usize,
}

/// An offer whose UDP candidates on `address` come first. Firefox offers one
/// for every interface, container bridges included, and a viewer checks them
/// in priority order: one that can reach only the address it reached this
/// host by (a phone over a VPN, say) would otherwise wait out every other
/// first. Only the viewer's order changes; Firefox keeps its own.
/// The video codecs a viewer is offered, best first. Measured on Firefox 156
/// with a page of text and pictures at 1280x800: AV1 is sharp again within a
/// quarter second of a jump and scrolls at ~2.5 Mbit/s with a low quantizer,
/// for ~40% more CPU than VP8, which takes a second to sharpen and scrolls
/// blocky at its ~5 Mbit/s ceiling; VP9 never quite sharpens. A viewer
/// without AV1 picks VP8.
const VIDEO_CODECS: [&str; 3] = ["AV1", "VP8", "VP9"];

/// What serves those codecs: redundancy and error correction. A
/// retransmission stream is kept when the codec it repairs is.
const VIDEO_COMPANIONS: [&str; 3] = ["RED", "ULPFEC", "FLEXFEC-03"];

/// The offer a viewer answers: its video codecs in [`VIDEO_CODECS`] order
/// (an answerer keeps the offer's order, and the sender uses the answer's
/// first), and no codec outside them. H.264 goes: Firefox encodes it only
/// with an OpenH264 plugin a fresh profile lacks, and a viewer that chose it
/// would see nothing. Firefox's own `setCodecPreferences` would do the
/// ordering, but leaves feedback lines for the codecs it removes, and Chrome
/// refuses such an offer. Firefox keeps its whole list; the answer is a part
/// of it. An offer with none of these codecs is returned as it came.
pub fn offer_codecs(offer: &str) -> String {
    let lines: Vec<&str> = offer.split_inclusive('\n').collect();
    let payload = |line: &str, attribute: &str| -> Option<String> {
        let rest = line.strip_prefix(attribute)?;
        Some(rest.split([' ', '\r', '\n']).next()?.to_string())
    };
    let mut names: HashMap<String, String> = HashMap::new();
    let mut repairs: HashMap<String, String> = HashMap::new();
    for line in &lines {
        if let Some(rest) = line.trim_end().strip_prefix("a=rtpmap:")
            && let Some((pt, codec)) = rest.split_once(' ')
        {
            let name = codec.split('/').next().unwrap_or_default();
            names.insert(pt.to_string(), name.to_ascii_uppercase());
        }
        if let Some(rest) = line.trim_end().strip_prefix("a=fmtp:")
            && let Some((pt, params)) = rest.split_once(' ')
            && let Some(apt) = params
                .split(';')
                .find_map(|p| p.trim().strip_prefix("apt="))
        {
            repairs.insert(pt.to_string(), apt.to_string());
        }
    }
    // Where a payload type goes: its codec's place, a repair stream right
    // after the codec it repairs, companions last; `None` drops it.
    let rank = |pt: &str| -> Option<usize> {
        let of = |pt: &str| -> Option<usize> {
            let name = names.get(pt)?;
            VIDEO_CODECS
                .iter()
                .position(|codec| codec == name)
                .map(|at| at * 2)
                .or_else(|| {
                    VIDEO_COMPANIONS
                        .contains(&name.as_str())
                        .then_some(VIDEO_CODECS.len() * 2)
                })
        };
        match names.get(pt).map(String::as_str) {
            Some("RTX") => repairs.get(pt).and_then(|apt| of(apt)).map(|at| at + 1),
            _ => of(pt),
        }
    };
    let mut in_video = false;
    let mut kept: HashSet<String> = HashSet::new();
    let mut out = String::with_capacity(offer.len());
    for line in &lines {
        if line.starts_with("m=") {
            in_video = line.starts_with("m=video ");
            if in_video {
                let end = &line[line.trim_end().len()..];
                let fields: Vec<&str> = line.trim_end().split(' ').collect();
                if fields.len() < 4 {
                    return offer.to_string();
                }
                let mut pts: Vec<&str> = fields[3..]
                    .iter()
                    .copied()
                    .filter(|pt| rank(pt).is_some())
                    .collect();
                if !pts.iter().any(|pt| {
                    names
                        .get(*pt)
                        .is_some_and(|n| VIDEO_CODECS.contains(&n.as_str()))
                }) {
                    return offer.to_string();
                }
                pts.sort_by_key(|pt| rank(pt));
                kept = pts.iter().map(|pt| pt.to_string()).collect();
                out.push_str(&format!("{} {}{end}", fields[..3].join(" "), pts.join(" ")));
                continue;
            }
        }
        if in_video {
            let about = ["a=rtpmap:", "a=fmtp:", "a=rtcp-fb:"]
                .iter()
                .find_map(|attribute| payload(line, attribute));
            // Feedback for every codec (`*`) stays; lines about a codec that
            // is not offered go.
            if let Some(pt) = about
                && pt != "*"
                && !kept.contains(&pt)
            {
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

pub fn offer_preferring(offer: &str, address: std::net::IpAddr) -> String {
    let address = address.to_canonical();
    offer
        .split_inclusive('\n')
        .map(|line| {
            let Some(rest) = line.strip_prefix("a=candidate:") else {
                return line.to_string();
            };
            let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
            let ours = fields.len() > 5
                && fields[2].eq_ignore_ascii_case("udp")
                && fields[4]
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.to_canonical() == address);
            let Some(component) = fields.get(1).and_then(|c| c.parse::<u32>().ok()) else {
                return line.to_string();
            };
            if !ours || !(1..=256).contains(&component) {
                return line.to_string();
            }
            // The highest a host candidate can claim (RFC 8445 5.1.2.1).
            let priority = (126u32 << 24) | (65535 << 8) | (256 - component);
            let mut fields = fields;
            let priority = priority.to_string();
            fields[3] = &priority;
            let end = &line[line.trim_end().len()..];
            format!("a=candidate:{}{end}", fields.join(" "))
        })
        .collect()
}

/// A prompt without its activity block, and the block summarized. A message
/// with no block, or a block that does not parse, comes back unchanged.
pub fn split_activity(text: &str) -> (String, Option<ActivitySummary>) {
    let Some((body, tail)) = text.rsplit_once(ACTIVITY_OPEN) else {
        return (text.to_string(), None);
    };
    let Some((json, _)) = tail.split_once(ACTIVITY_CLOSE) else {
        return (text.to_string(), None);
    };
    #[derive(Deserialize)]
    struct Block {
        agent: String,
        steps: Vec<Step>,
        total: usize,
    }
    match serde_json::from_str::<Block>(json) {
        Ok(block) => (
            body.to_string(),
            Some(ActivitySummary {
                agent: block.agent,
                steps: block
                    .steps
                    .into_iter()
                    .take(SUMMARY_STEPS)
                    .map(|s| s.summary)
                    .collect(),
                total: block.total,
            }),
        ),
        Err(_) => (text.to_string(), None),
    }
}

// ------------------------------------------------------------------- status

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub agent: String,
    pub running: bool,
    pub headless: bool,
    pub viewport: (u32, u32),
    pub tabs: Vec<Tab>,
    /// The active tab: the one the agent last acted on, or the human last
    /// selected while in control.
    pub active_tab: Option<String>,
    pub human: bool,
    pub private_mode: bool,
    /// Steps recorded and not yet handed over.
    pub recorded_steps: usize,
    pub webrtc: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tab {
    pub id: String,
    pub url: String,
    pub title: String,
}

/// One viewer frame.
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Changes when the pixels do.
    pub etag: String,
}

/// A viewer's input, in viewport CSS pixels.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    Pointer {
        kind: Pointer,
        x: f64,
        y: f64,
        /// DOM numbering: 0 left, 1 middle, 2 right.
        button: u8,
    },
    Wheel {
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
    },
    /// A DOM `KeyboardEvent.key`.
    Key {
        down: bool,
        key: String,
    },
    Text(String),
    Navigate(String),
    Back,
    Forward,
    Reload,
    SelectTab(String),
    NewTab(Option<String>),
    CloseTab(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    Move,
    Down,
    Up,
}

/// A browser, as a viewer holds it for one request. Short-lived on purpose:
/// holding one keeps the agent's browser alive.
#[derive(Clone)]
pub struct LiveBrowser {
    agent: String,
    browser: Arc<Browser>,
}

impl LiveBrowser {
    pub fn agent(&self) -> &str {
        &self.agent
    }

    /// The running session, if there is one. Never starts Firefox.
    async fn running(&self) -> Option<(bidi::Client, String, bool)> {
        let live = self.browser.live.lock().await;
        let live = live.as_ref()?;
        if live.client.is_closed() {
            return None;
        }
        Some((live.client.clone(), live.context.clone(), live.headless))
    }

    /// Whether Firefox is running, without starting it.
    pub async fn is_running(&self) -> bool {
        self.running().await.is_some()
    }

    async fn need_running(&self) -> Result<(bidi::Client, String, bool)> {
        self.running()
            .await
            .ok_or_else(|| anyhow!("the browser is not running"))
    }

    pub async fn status(&self) -> Status {
        let shared = &self.browser.shared;
        let (human, private_mode, recorded_steps) = {
            let state = shared.lock();
            (state.human, state.private, state.trace.len())
        };
        let mut status = Status {
            agent: self.agent.clone(),
            running: false,
            headless: self.browser.config.headless,
            viewport: self.browser.current_viewport(),
            tabs: Vec::new(),
            active_tab: None,
            human,
            private_mode,
            recorded_steps,
            webrtc: false,
        };
        // A launch holds the session for seconds; it is reported once it
        // finishes, not waited for here.
        let running = tokio::time::timeout(LAUNCH_WAIT, self.running()).await;
        let Ok(Some((client, context, headless))) = running else {
            return status;
        };
        status.running = true;
        status.headless = headless;
        status.tabs = tabs(&client).await;
        status.active_tab = Some(match self.follow(&client, &status.tabs).await {
            Some(shown) => shown,
            None => context,
        });
        status.webrtc = self.chrome(&client).await.is_some();
        status
    }

    /// Make the tab the human should see next the active one, at the
    /// session's viewport (a popup asks for a small window): asked for with
    /// every status, since a viewer follows the active tab and looks again
    /// whenever a tab opens or closes. `None` when nothing is to be shown, or
    /// the tab is gone.
    async fn follow(&self, client: &bidi::Client, open: &[Tab]) -> Option<String> {
        let tab = {
            let mut state = self.browser.shared.lock();
            let tab = state.follow.take();
            tab.filter(|_| state.human)?
        };
        if !open.iter().any(|t| t.id == tab) {
            return None;
        }
        // A tab that keeps its own size still shows; coordinates are told
        // in the session's viewport either way.
        let _ = self.pin(client, &tab).await;
        self.browser.switch_to(tab.clone()).await;
        Some(tab)
    }

    /// Start Firefox if it is not running, as the agent's first action would.
    pub async fn open(&self) -> Result<()> {
        let _operation = self.browser.operation.lock().await;
        self.browser.ensure_started().await
    }

    /// A JPEG of `tab` (the active tab when `None`), or `None` when its
    /// pixels are still those of `since`.
    pub async fn frame(
        &self,
        tab: Option<&str>,
        quality: u8,
        since: Option<&str>,
    ) -> Result<Option<Frame>> {
        let (client, active, _) = self.need_running().await?;
        let context = tab.filter(|t| !t.is_empty()).unwrap_or(&active);
        let result = client
            .call_within(
                "browsingContext.captureScreenshot",
                json!({
                    "context": context,
                    "origin": "viewport",
                    "format": { "type": "image/jpeg", "quality": f64::from(quality.clamp(1, 100)) / 100.0 },
                }),
                Duration::from_secs(10),
            )
            .await?;
        let data = result["data"]
            .as_str()
            .ok_or_else(|| anyhow!("the browser returned a frame with no data"))?;
        let etag = format!("{:016x}", crate::fingerprint(data.as_bytes()));
        if since == Some(etag.as_str()) {
            return Ok(None);
        }
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(data)
            .context("the browser's frame was not valid base64")?;
        let (width, height) = jpeg_size(&jpeg).unwrap_or(self.browser.current_viewport());
        Ok(Some(Frame {
            jpeg,
            width,
            height,
            etag,
        }))
    }

    /// Firefox's chrome context, if this Firefox lets us script it.
    async fn chrome(&self, client: &bidi::Client) -> Option<String> {
        if !self.browser.shared.streams() {
            return None;
        }
        if let Some(known) = self.browser.shared.lock().chrome.clone() {
            return known;
        }
        let probed = client
            .call_within(
                "browsingContext.getTree",
                json!({ "moz:scope": "chrome" }),
                Duration::from_secs(5),
            )
            .await
            .ok()
            .and_then(|tree| tree["contexts"][0]["context"].as_str().map(String::from));
        self.browser.shared.lock().chrome = Some(probed.clone());
        probed
    }

    /// Call the stream manager in the chrome context, installing it first.
    async fn webrtc(&self, call: &str) -> Result<String> {
        let (client, _, _) = self.need_running().await?;
        let chrome = self.chrome(&client).await.ok_or_else(|| {
            anyhow!("this Firefox does not allow native streaming; use frames instead")
        })?;
        let evaluate = |expression: String| {
            let client = client.clone();
            let chrome = chrome.clone();
            async move {
                let result = client
                    .call_within(
                        "script.evaluate",
                        json!({
                            "expression": expression,
                            "target": { "context": chrome },
                            "awaitPromise": true,
                        }),
                        Duration::from_secs(15),
                    )
                    .await?;
                if result["type"] == "exception" {
                    bail!(
                        "{}",
                        result["exceptionDetails"]["text"]
                            .as_str()
                            .unwrap_or("the stream failed in Firefox")
                    );
                }
                Ok(result["result"]["value"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string())
            }
        };
        evaluate(WEBRTC.to_string()).await?;
        evaluate(format!("window.__bruhLive.{call}")).await
    }

    /// Start streaming `tab` (the active tab when `None`): Firefox's offer.
    pub async fn start_stream(&self, tab: Option<&str>) -> Result<(String, String)> {
        let (_, active, _) = self.need_running().await?;
        let context = tab.filter(|t| !t.is_empty()).unwrap_or(&active).to_string();
        let id = uuid::Uuid::new_v4().to_string();
        let (w, h) = self.browser.current_viewport();
        let evicted = {
            let mut state = self.browser.shared.lock();
            state.streams.push_back(id.clone());
            (state.streams.len() > MAX_STREAMS).then(|| state.streams.pop_front())
        };
        if let Some(Some(old)) = evicted {
            let _ = self.webrtc(&format!("stop({})", js(&old))).await;
        }
        match self
            .webrtc(&format!("start({}, {}, {w}, {h})", js(&id), js(&context)))
            .await
        {
            Ok(offer) => Ok((id, offer_codecs(&offer))),
            Err(error) => {
                self.browser.shared.lock().streams.retain(|s| s != &id);
                Err(error)
            }
        }
    }

    pub async fn answer_stream(&self, id: &str, sdp: &str) -> Result<()> {
        self.known_stream(id)?;
        self.webrtc(&format!("answer({}, {})", js(id), js(sdp)))
            .await
            .map(|_| ())
    }

    pub async fn switch_stream(&self, id: &str, tab: &str) -> Result<()> {
        self.known_stream(id)?;
        let (w, h) = self.browser.current_viewport();
        self.webrtc(&format!("show({}, {}, {w}, {h})", js(id), js(tab)))
            .await
            .map(|_| ())
    }

    pub async fn stop_stream(&self, id: &str) -> Result<()> {
        let known = {
            let mut state = self.browser.shared.lock();
            let before = state.streams.len();
            state.streams.retain(|s| s != id);
            before != state.streams.len()
        };
        if known && self.running().await.is_some() {
            self.webrtc(&format!("stop({})", js(id))).await?;
        }
        Ok(())
    }

    fn known_stream(&self, id: &str) -> Result<()> {
        if self.browser.shared.lock().streams.iter().any(|s| s == id) {
            Ok(())
        } else {
            bail!("no such stream; start another")
        }
    }

    /// Pause the agent and hand the browser to a human, starting Firefox if
    /// it is not running. Returns once no agent action is in flight, or after
    /// [`TAKE_WAIT`] if one will not finish.
    ///
    /// Recording starts only once no agent action is running: an action that
    /// outlasts the wait goes on, and what it does is not the human's repro.
    pub async fn take_control(&self) -> Result<()> {
        let shared = &self.browser.shared;
        {
            let mut state = shared.lock();
            if state.human {
                return Ok(());
            }
            // Before waiting: nothing new may start while the wait runs.
            state.human = true;
            // The agent may have focused another tab since the human last typed.
            state.focused = None;
            state.trace.start();
        };
        shared.changed();
        // Recording is armed by a task of its own, once the takeover has
        // started (or its caller went away) and no agent action runs: a
        // caller that goes away mid-wait cannot leave the human in control
        // with nothing recorded.
        let (ready, started) = tokio::sync::oneshot::channel::<()>();
        let browser = self.browser.clone();
        tokio::spawn(async move {
            let _ = started.await;
            let _operation = browser.operation.lock().await;
            let mut state = browser.shared.lock();
            state.recording = state.human;
        });
        let operation = tokio::time::timeout(TAKE_WAIT, self.browser.operation.lock()).await;
        if let Err(error) = self.browser.ensure_started().await {
            let mut state = shared.lock();
            state.human = false;
            state.recording = false;
            // Nothing was recorded: the clock starts with whatever is.
            if state.trace.len() == 0 {
                state.trace.started = None;
            }
            drop(state);
            shared.changed();
            return Err(error);
        }
        if let Some((client, context, _)) = self.running().await
            && let Some((url, _)) = location(&client, &context).await
        {
            shared.lock().trace.place(&context, &url);
        }
        // No agent action runs: recording is on before this returns, so input
        // the caller sends next is recorded. The task covers the other cases.
        if let Ok(_operation) = operation {
            let mut state = shared.lock();
            state.recording = state.human;
        }
        let _ = ready.send(());
        Ok(())
    }

    /// Hand the browser back: release anything held, make the agent look
    /// afresh, and stop recording.
    pub async fn release_control(&self) -> Result<()> {
        let shared = &self.browser.shared;
        if !shared.lock().human {
            return Ok(());
        }
        let operation = tokio::time::timeout(TAKE_WAIT, self.browser.operation.lock()).await;
        let captured = shared.lock().captured.take();
        if let Some((client, context, _)) = self.running().await {
            // A press held in a frame is held in the frame's input state.
            if let Some(captured) = captured.filter(|c| c.context != context) {
                let _ = client
                    .call(
                        "input.releaseActions",
                        json!({ "context": captured.context }),
                    )
                    .await;
            }
            let _ = client
                .call("input.releaseActions", json!({ "context": context }))
                .await;
        }
        // What the model was last shown is not what the page is now.
        self.browser.last_shot.lock().await.clear();
        self.browser.last_elements.lock().await.clear();
        {
            let mut state = shared.lock();
            end_private(&mut state);
            state.human = false;
            state.recording = false;
            state.focused = None;
            state.follow = None;
            state.popup = None;
            // Nothing was recorded: the clock starts with whatever is.
            if state.trace.len() == 0 {
                state.trace.started = None;
            }
        }
        drop(operation);
        shared.changed();
        Ok(())
    }

    pub fn set_private(&self, on: bool) -> Result<()> {
        let shared = &self.browser.shared;
        {
            let mut state = shared.lock();
            if !state.human {
                bail!("take control of the browser first");
            }
            if on == state.private {
                return Ok(());
            }
            if on {
                state.private = true;
                state.unrecorded = 0;
            } else {
                end_private(&mut state);
            }
        }
        shared.changed();
        Ok(())
    }

    /// Mark a moment for the agent: a note and a screenshot it can open.
    /// Allowed whoever holds control — "look at this" needs no takeover. In
    /// private mode nothing is captured at all, the screenshot included.
    pub async fn mark(&self, note: &str, tab: Option<&str>) -> Result<()> {
        {
            let mut state = self.browser.shared.lock();
            if state.private {
                state.unrecorded += 1;
                return Ok(());
            }
        }
        let (client, active, _) = self.need_running().await?;
        let context = tab.filter(|t| !t.is_empty()).unwrap_or(&active);
        let shot = client
            .call(
                "browsingContext.captureScreenshot",
                json!({ "context": context, "origin": "viewport", "format": { "type": "image/png" } }),
            )
            .await?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(shot["data"].as_str().unwrap_or_default())
            .context("the browser's screenshot was not valid base64")?;
        let path = self.browser.shot_path();
        let saved = bruh_core::write_private_shot(&path, &bytes).is_ok();
        let url = location(&client, context)
            .await
            .map(|(u, _)| clip(&u, URL_MAX));
        let note = clip(note.trim(), 500);
        let summary = if note.is_empty() {
            "Marked this moment".to_string()
        } else {
            format!("Marked this moment: {note}")
        };
        let step = Step::new(
            "mark",
            summary,
            [
                (
                    "note",
                    if note.is_empty() {
                        Value::Null
                    } else {
                        json!(note)
                    },
                ),
                ("url", url.map(Value::from).unwrap_or(Value::Null)),
                (
                    "screenshot",
                    if saved {
                        json!(path.display().to_string())
                    } else {
                        Value::Null
                    },
                ),
            ],
        );
        let shared = &self.browser.shared;
        let mut state = shared.lock();
        // Private mode began while the screenshot was being taken.
        if state.private {
            state.unrecorded += 1;
            drop(state);
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        state.trace.push(step);
        state.trace.taken |= state.human;
        drop(state);
        shared.changed();
        Ok(())
    }

    pub fn discard_activity(&self) {
        let shared = &self.browser.shared;
        {
            let mut state = shared.lock();
            let urls = std::mem::take(&mut state.trace.urls);
            let started = state.human.then(Instant::now);
            state.trace = Trace {
                urls,
                started,
                ..Trace::default()
            };
        }
        shared.changed();
    }

    /// The steps, taken without an await between taking them and returning,
    /// so a caller that is cancelled loses nothing it did not already hold.
    /// Where the page is, asked first, is bounded: a hung page must not hold
    /// the human's message.
    async fn take_activity(&self) -> Option<Activity> {
        let shared = &self.browser.shared;
        if shared.lock().trace.len() == 0 {
            return None;
        }
        let running = tokio::time::timeout(LAUNCH_WAIT, self.running())
            .await
            .ok()
            .flatten();
        let (url, title) = match running {
            Some((client, context, _)) => location(&client, &context).await.unwrap_or_default(),
            None => Default::default(),
        };
        // The page's own words: bounded like every other.
        let (url, title) = (clip(&url, URL_MAX), clip(&title, VALUE_MAX));
        let (w, h) = self.browser.current_viewport();
        let activity = {
            let mut state = shared.lock();
            if state.trace.len() == 0 {
                return None;
            }
            let activity = Activity {
                agent: self.agent.clone(),
                url,
                title,
                viewport: format!("{w}x{h}"),
                steps: std::mem::take(&mut state.trace.steps),
                omitted: std::mem::take(&mut state.trace.omitted),
                held: state.human,
                taken: state.trace.taken,
                started: state.trace.started,
            };
            state.trace.diagnostics = 0;
            state.trace.taken = false;
            // A recording that continues keeps its clock; a finished one
            // starts afresh next time.
            if !state.human {
                state.trace.started = None;
            }
            activity
        };
        shared.changed();
        Some(activity)
    }

    /// Apply a human's input in order. Refused unless they hold control.
    ///
    /// After a batch that ends a click, whether focus is now in something to
    /// type into, so a phone can open its keyboard as the page itself would;
    /// `None` when nothing was clicked.
    pub async fn input(&self, tab: Option<&str>, events: Vec<Input>) -> Result<Option<bool>> {
        let clicked = events.iter().any(|event| {
            matches!(
                event,
                Input::Pointer {
                    kind: Pointer::Up,
                    ..
                }
            )
        });
        if !self.browser.shared.lock().human {
            bail!("take control of the browser first");
        }
        let _operation = self.browser.operation.lock().await;
        // Again under the lock: control may have been returned while this
        // waited, and input applied now would land on the agent's page.
        if !self.browser.shared.lock().human {
            bail!("take control of the browser first");
        }
        let (client, active, _) = self.need_running().await?;
        let mut context = tab.filter(|t| !t.is_empty()).unwrap_or(&active).to_string();
        // The viewport the viewer was told, which its points are in, and each
        // tab's own as measured now.
        let told = self.browser.current_viewport();
        let mut measured: HashMap<String, (u32, u32)> = HashMap::new();
        let mut viewport = told;
        let mut batch = Batch::default();
        for event in events {
            // A click can move focus into a frame, and a wheel can move the
            // frame itself. Apply those inputs before aiming the next kind.
            if let Some(kind) = batch.kind
                && !matches!(
                    (kind, &event),
                    (Source::Pointer, Input::Pointer { .. })
                        | (Source::Wheel, Input::Wheel { .. })
                        | (Source::Key, Input::Key { .. })
                )
                && let Some((to, group)) = batch.finish()
            {
                self.perform(&client, &context, &to, group).await?;
            }
            if matches!(event, Input::Pointer { .. } | Input::Wheel { .. }) {
                viewport = match measured.get(&context) {
                    Some(size) => *size,
                    None => {
                        let size = page_size(&client, &context).await.unwrap_or(told);
                        measured.insert(context.clone(), size);
                        size
                    }
                };
            }
            // Where the human pointed in what they see: the page as it is.
            let event = onto_page(event, told, viewport);
            // Where it goes: the tab, or the frame in it that a person's
            // input would reach, in that frame's coordinates.
            let (event, target) = match event {
                Input::Pointer { kind, x, y, button } => {
                    let (x, y) = clamp_point(x, y, viewport);
                    let (target, x, y) = self
                        .aim_pointer(&client, &context, kind, x, y, button)
                        .await;
                    let (x, y) = (x as f64, y as f64);
                    (Input::Pointer { kind, x, y, button }, target)
                }
                Input::Wheel {
                    x,
                    y,
                    delta_x,
                    delta_y,
                } => {
                    let (x, y) = clamp_point(x, y, viewport);
                    let at = crate::spot(&client, &context, x, y).await;
                    if at.lost.is_none() && !at.above.is_empty() {
                        if let Some((to, group)) = batch.finish() {
                            self.perform(&client, &context, &to, group).await?;
                        }
                        self.frame_wheel(
                            &client,
                            &at,
                            delta_x.round() as i64,
                            delta_y.round() as i64,
                        )
                        .await?;
                        continue;
                    }
                    let target = context.clone();
                    let (x, y) = (x as f64, y as f64);
                    let wheel = Input::Wheel {
                        x,
                        y,
                        delta_x,
                        delta_y,
                    };
                    (wheel, target)
                }
                // Once per run of keys: focus moves only once they are sent.
                Input::Key { .. } => {
                    let target = match batch.keys_to() {
                        Some(target) => target.to_string(),
                        None => focused_context(&client, &context).await,
                    };
                    (event, target)
                }
                event => (event, context.clone()),
            };
            if let Some((to, group)) = batch.add(&event, &target) {
                self.perform(&client, &context, &to, group).await?;
            }
            match event {
                Input::Pointer { .. } | Input::Wheel { .. } | Input::Key { .. } => {}
                Input::Text(text) => {
                    self.focus(&client, &context).await?;
                    let to = focused_context(&client, &context).await;
                    perform(&client, &to, crate::input::live_text(&text)).await?;
                }
                Input::Navigate(url) => {
                    let url = crate::url(&url);
                    let said = clip(&url, URL_MAX);
                    let recorded = self.record_viewer(
                        &context,
                        "navigate",
                        format!("Opened {said} from the address bar"),
                        [("url", json!(said))],
                    );
                    let went = client
                        .call(
                            "browsingContext.navigate",
                            json!({ "context": context, "url": url, "wait": "none" }),
                        )
                        .await;
                    self.went(&context, "navigate", recorded, went)?;
                }
                Input::Back | Input::Forward => {
                    let (delta, kind, summary) = match event {
                        Input::Back => (-1, "back", "Went back"),
                        _ => (1, "forward", "Went forward"),
                    };
                    let recorded = self.record_viewer(&context, kind, summary.to_string(), []);
                    let went = client
                        .call(
                            "browsingContext.traverseHistory",
                            json!({ "context": context, "delta": delta }),
                        )
                        .await;
                    self.went(&context, kind, recorded, went)?;
                }
                Input::Reload => {
                    let recorded =
                        self.record_viewer(&context, "reload", "Reloaded the page".to_string(), []);
                    let went = client
                        .call(
                            "browsingContext.reload",
                            json!({ "context": context, "wait": "none" }),
                        )
                        .await;
                    self.went(&context, "reload", recorded, went)?;
                }
                Input::SelectTab(tab) => {
                    self.pin(&client, &tab).await?;
                    self.focus(&client, &tab).await?;
                    let url = location(&client, &tab)
                        .await
                        .map(|(u, _)| clip(&u, URL_MAX));
                    self.record_viewer(
                        &tab,
                        "tab",
                        format!(
                            "Switched to the tab at {}",
                            url.as_deref().unwrap_or("about:blank")
                        ),
                        [("url", url.map(Value::from).unwrap_or(Value::Null))],
                    );
                    self.browser.switch_to(tab.clone()).await;
                    context = tab;
                }
                Input::NewTab(url) => {
                    let created = client
                        .call("browsingContext.create", json!({ "type": "tab" }))
                        .await?;
                    let tab = created["context"]
                        .as_str()
                        .ok_or_else(|| anyhow!("the browser opened no tab"))?
                        .to_string();
                    self.pin(&client, &tab).await?;
                    let url = url.filter(|u| !u.trim().is_empty()).map(|u| crate::url(&u));
                    let said = url.as_deref().map(|url| clip(url, URL_MAX));
                    let recorded = self.record_viewer(
                        &tab,
                        "new_tab",
                        match &said {
                            Some(url) => format!("Opened a new tab at {url}"),
                            None => "Opened a new tab".to_string(),
                        },
                        [("url", said.clone().map(Value::from).unwrap_or(Value::Null))],
                    );
                    if let Some(url) = url {
                        let went = client
                            .call(
                                "browsingContext.navigate",
                                json!({ "context": tab, "url": url, "wait": "none" }),
                            )
                            .await;
                        self.went(&tab, "new_tab", recorded, went)?;
                    }
                    self.focus(&client, &tab).await?;
                    self.browser.switch_to(tab.clone()).await;
                    context = tab;
                }
                Input::CloseTab(tab) => {
                    self.record_viewer(&tab, "close_tab", "Closed a tab".to_string(), []);
                    client
                        .call("browsingContext.close", json!({ "context": tab }))
                        .await?;
                    if tab == context {
                        // Somewhere left to look: the first tab remaining.
                        if let Some(next) = tabs(&client).await.into_iter().next() {
                            self.focus(&client, &next.id).await?;
                            self.browser.switch_to(next.id.clone()).await;
                            context = next.id;
                        }
                    }
                }
            }
        }
        if let Some((to, group)) = batch.finish() {
            self.perform(&client, &context, &to, group).await?;
        }
        Ok(match clicked {
            true => Some(editable_focus(&client, &context).await),
            false => None,
        })
    }

    /// Send `actions` to `target`, the tab `tab` or a frame in it, with the
    /// tab focused for input.
    async fn perform(
        &self,
        client: &bidi::Client,
        tab: &str,
        target: &str,
        actions: Value,
    ) -> Result<()> {
        self.focus(client, tab).await?;
        let sent = perform(client, target, actions).await;
        // A frame removed mid-press holds nothing any longer.
        if sent.is_err() {
            let mut state = self.browser.shared.lock();
            if state.captured.as_ref().is_some_and(|c| c.context == target) {
                state.captured = None;
            }
        }
        sent
    }

    // Firefox delivers the wheel to the frame but can stop scrolling at
    // the process boundary, even if the frame has no scrollbar at all.
    async fn frame_wheel(
        &self,
        client: &bidi::Client,
        at: &crate::Spot,
        dx: i64,
        dy: i64,
    ) -> Result<()> {
        let (tab, x, y) = &at.above[0];
        let frame = &at.context;
        let _ = crate::eval_value(client, frame, &format!("({FRAME_WHEEL})()")).await;
        let actions = crate::input::scroll(at.x.max(0), at.y.max(0), dx, dy);
        let sent = self.perform(client, tab, frame, actions).await;
        let pass = crate::eval_value(client, frame, WHEEL_END).await;
        sent?;
        if !pass.is_ok_and(|v| v["value"] == true) {
            return Ok(());
        }
        // Do not move the page a second time if it already scrolled or
        // if the frame under the pointer disappeared during dispatch.
        let now = crate::spot(client, tab, *x, *y).await;
        if now.lost.is_some()
            || now.context != *frame
            || now.x != at.x
            || now.y != at.y
            || now.above != at.above
        {
            return Ok(());
        }
        for (parent, x, y) in at.above.iter().rev() {
            let apply = chain_wheel(*x, *y, dx, dy);
            if !crate::eval_value(client, parent, &apply)
                .await
                .is_ok_and(|v| v["value"] == true)
            {
                break;
            }
        }
        Ok(())
    }

    /// Where one pointer event at `(x, y)` in `tab` goes, and at what point
    /// there. A press holds the rest of its gesture, as a browser's does: a
    /// drag goes on to the document it began in, whatever it crosses, and a
    /// button pressed in a frame is released in that frame. Otherwise, the
    /// browsing context under the point.
    async fn aim_pointer(
        &self,
        client: &bidi::Client,
        tab: &str,
        kind: Pointer,
        x: i64,
        y: i64,
        button: u8,
    ) -> (String, i64, i64) {
        let held = {
            let state = self.browser.shared.lock();
            state.captured.clone().filter(|c| c.tab == tab)
        };
        let (target, at_x, at_y) = match &held {
            Some(captured) => {
                let (at_x, at_y) = captured.place(x, y);
                (captured.context.clone(), at_x, at_y)
            }
            None => aim(client, tab, x, y).await,
        };
        match kind {
            Pointer::Move => {}
            Pointer::Down => {
                // Measured once, as the press starts: the frame's own
                // viewport bounds where a drag out of it may go.
                let size = match held.is_none() && target != tab {
                    true => viewport_of(client, &target).await,
                    false => None,
                };
                let mut state = self.browser.shared.lock();
                let captured = match state.captured.as_mut().filter(|c| c.tab == tab) {
                    Some(captured) => captured,
                    None => state.captured.insert(Captured {
                        tab: tab.to_string(),
                        context: target.clone(),
                        dx: x - at_x,
                        dy: y - at_y,
                        size,
                        buttons: Vec::new(),
                    }),
                };
                if !captured.buttons.contains(&button) {
                    captured.buttons.push(button);
                }
            }
            Pointer::Up => {
                let mut state = self.browser.shared.lock();
                if let Some(captured) = state.captured.as_mut().filter(|c| c.tab == tab) {
                    captured.buttons.retain(|b| *b != button);
                    if captured.buttons.is_empty() {
                        state.captured = None;
                    }
                }
            }
        }
        (target, at_x, at_y)
    }

    /// Focus a tab for input once, not before every event: activation is a
    /// round trip, and input arrives many times a second.
    async fn focus(&self, client: &bidi::Client, context: &str) -> Result<()> {
        if self.browser.shared.lock().focused.as_deref() == Some(context) {
            return Ok(());
        }
        crate::focus_page(client, context).await?;
        self.browser.shared.lock().focused = Some(context.to_string());
        Ok(())
    }

    /// The viewport every agent tab has, so frames and coordinates agree.
    async fn pin(&self, client: &bidi::Client, context: &str) -> Result<()> {
        let observed = bidi::Session::on(client.clone(), context.to_string())
            .set_viewport(self.browser.target_viewport())
            .await?;
        self.browser.set_observed_viewport(observed);
        Ok(())
    }

    /// A step the viewer itself caused. The commit that follows a navigation
    /// completes this step (`arrived`) rather than adding one of its own.
    fn record_viewer<'a>(
        &self,
        context: &str,
        kind: &str,
        summary: String,
        details: impl IntoIterator<Item = (&'a str, Value)>,
    ) -> bool {
        self.browser
            .shared
            .record(Step::new(kind, summary, details).within(context))
    }

    /// What became of a navigation a viewer command started, told to the
    /// step `recorded` for it (and to no older one, should it not have been).
    /// One the browser refused (back with no history, an address it cannot
    /// open) never arrives: its step says so and stops waiting. One begun by
    /// navigate (an address, a new tab's) or reload is known by the id the
    /// browser returns, should it fail later; back and forward return none,
    /// and wait for the browser's word that they arrived, or [`ARRIVAL_WAIT`].
    fn went(&self, tab: &str, kind: &str, recorded: bool, result: Result<Value>) -> Result<()> {
        if recorded {
            let mut guard = self.browser.shared.lock();
            let state = &mut *guard;
            if let Some(step) = state.trace.waiting(tab).filter(|step| step.kind == kind) {
                match &result {
                    Err(error) => {
                        let error = clip(&format!("{error:#}"), VALUE_MAX);
                        step.details.insert("failed".into(), json!(error));
                    }
                    Ok(begun) => {
                        let navigation = begun["navigation"].as_str().map(str::to_string);
                        if let Some(id) = &navigation
                            && let Some(at) = state.failed_navigations.iter().position(|f| f == id)
                        {
                            state.failed_navigations.remove(at);
                            step.details.insert("failed".into(), json!(LOAD_FAILED));
                        }
                        step.navigation = navigation;
                    }
                }
            }
        }
        result.map(drop)
    }
}

/// Whether focus, followed into frames and open shadow roots, is in
/// something a person types into. What cannot be told is no: a keyboard is
/// not opened on a guess.
async fn editable_focus(client: &bidi::Client, context: &str) -> bool {
    let mut context = context.to_string();
    for _ in 0..=crate::refs::FRAME_DEPTH {
        let Ok(value) = crate::eval_value(client, &context, EDITABLE_FOCUS).await else {
            return false;
        };
        if value["type"] == "boolean" {
            return value["value"] == true;
        }
        match crate::refs::parse_frame_at(&value) {
            crate::refs::FrameAt::Frame { frame, .. } => context = frame.context,
            _ => return false,
        }
    }
    false
}

pub(crate) const EDITABLE_FOCUS: &str = r#"(() => {
  let el = document.activeElement;
  for (let i = 0; el && i < 20; i++) {
    if (el.shadowRoot && el.shadowRoot.activeElement) { el = el.shadowRoot.activeElement; continue; }
    if (/^(IFRAME|FRAME)$/.test(el.tagName)) return [el.contentWindow, 0, 0, 'focused frame'];
    break;
  }
  if (!el) return false;
  if (el.isContentEditable) return true;
  if (el.disabled || el.readOnly) return false;
  if (el.tagName === 'TEXTAREA') return true;
  if (el.tagName !== 'INPUT') return false;
  const type = (el.getAttribute('type') || 'text').toLowerCase();
  // A phone opens a picker for these, not a keyboard.
  return !['button', 'submit', 'reset', 'checkbox', 'radio', 'range', 'color', 'file', 'image', 'hidden',
    'date', 'time', 'datetime-local', 'month', 'week'].includes(type);
})()"#;

/// Leave private mode, saying in the trace that something is missing.
fn end_private(state: &mut State) {
    if !state.private {
        return;
    }
    state.private = false;
    let missing = std::mem::take(&mut state.unrecorded);
    state.trace.push(Step::new(
        "private",
        match missing {
            0 => "Private mode was on for a while; nothing from it was recorded".to_string(),
            n => format!("Private mode was on: {n} step(s) were not recorded"),
        },
        [("unrecorded", json!(missing))],
    ));
    state.trace.taken |= state.human;
}

async fn perform(client: &bidi::Client, context: &str, actions: Value) -> Result<()> {
    client
        .call(
            "input.performActions",
            json!({ "context": context, "actions": actions }),
        )
        .await
        .map(|_| ())
}

/// A tab's own viewport now, which can differ from the session's: Firefox
/// takes room from the page for a bar of its own, and a window a page opened
/// can resize itself. `None` when the page cannot be asked.
async fn page_size(client: &bidi::Client, context: &str) -> Option<(u32, u32)> {
    let (w, h) = viewport_of(client, context).await?;
    Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)).filter(|(w, h)| *w > 0 && *h > 0)
}

/// A pointer or wheel event in the viewport the viewer was told (`told`),
/// moved onto the page as it is (`page`). The viewer shows the page as it
/// is, its own size, and scales the point the human chose in that picture into
/// the viewport status gives; sent unmapped, a click on a page shrunk by a bar
/// lands lower than the human aimed, on whatever is below. Other events are
/// unchanged.
fn onto_page(event: Input, told: (u32, u32), page: (u32, u32)) -> Input {
    if told == page || told.0 == 0 || told.1 == 0 {
        return event;
    }
    let sx = f64::from(page.0) / f64::from(told.0);
    let sy = f64::from(page.1) / f64::from(told.1);
    match event {
        Input::Pointer { kind, x, y, button } => Input::Pointer {
            kind,
            x: x * sx,
            y: y * sy,
            button,
        },
        Input::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => Input::Wheel {
            x: x * sx,
            y: y * sy,
            delta_x: delta_x * sx,
            delta_y: delta_y * sy,
        },
        event => event,
    }
}

/// A point held into the viewport, as the browser would otherwise refuse it.
fn clamp_point(x: f64, y: f64, (w, h): (u32, u32)) -> (i64, i64) {
    let clamp = |v: f64, max: u32| (v.round() as i64).clamp(0, i64::from(max.max(1)) - 1);
    (clamp(x, w), clamp(y, h))
}

/// The browsing context a person's input at `(x, y)` in `tab` reaches, and
/// the point in its own coordinates. Firefox delivers input to the document
/// of the context it is sent to: sent to the tab, a click over a frame from
/// another site lands on the `<iframe>` element and never reaches the button
/// inside (a payment provider's, a sign-in's). Followed into such frames as
/// the tool's own clicks are; a frame the browser will not name keeps the
/// input on the tab, where it went before.
async fn aim(client: &bidi::Client, tab: &str, x: i64, y: i64) -> (String, i64, i64) {
    let spot = crate::spot(client, tab, x, y).await;
    match spot.lost {
        Some(_) => (tab.to_string(), x, y),
        None => (spot.context, spot.x.max(0), spot.y.max(0)),
    }
}

/// The browsing context keys typed in `tab` reach: focus, followed into
/// frames. Sent to the tab while a frame has focus, a key reaches the
/// `<iframe>` element, not the field in it.
async fn focused_context(client: &bidi::Client, tab: &str) -> String {
    let mut context = tab.to_string();
    for _ in 0..crate::refs::FRAME_DEPTH {
        let Ok(value) = crate::eval_value(client, &context, FOCUSED_FRAME).await else {
            break;
        };
        match crate::refs::parse_frame_at(&value) {
            crate::refs::FrameAt::Frame { frame, .. } => context = frame.context,
            _ => break,
        }
    }
    context
}

pub(crate) const FOCUSED_FRAME: &str = r#"(() => {
  let el = document.activeElement;
  for (let i = 0; el && i < 20; i++) {
    if (el.shadowRoot && el.shadowRoot.activeElement) { el = el.shadowRoot.activeElement; continue; }
    if (/^(IFRAME|FRAME)$/.test(el.tagName)) return [el.contentWindow, 0, 0, 'focused frame'];
    break;
  }
  return null;
})()"#;

/// A frame's own viewport, which the browser refuses a pointer outside of.
async fn viewport_of(client: &bidi::Client, context: &str) -> Option<(i64, i64)> {
    let value = crate::eval_value(client, context, "[innerWidth, innerHeight]")
        .await
        .ok()?;
    let size = value["value"].as_array()?;
    let side = |i: usize| size.get(i)?["value"].as_f64().map(|v| v as i64);
    Some((side(0)?, side(1)?))
}

/// A press, and the browsing context the rest of its gesture goes to.
#[derive(Clone, Debug)]
struct Captured {
    /// The tab it was pressed in.
    tab: String,
    /// The tab itself, or the frame in it under the press.
    context: String,
    /// Where that context's origin is in the tab's viewport.
    dx: i64,
    dy: i64,
    /// Its own viewport, where it could be measured.
    size: Option<(i64, i64)>,
    /// The buttons held, in DOM numbering.
    buttons: Vec<u8>,
}

impl Captured {
    /// A point in the tab's viewport, in the captured context's, held into
    /// it: a drag that leaves a frame goes on at its edge.
    fn place(&self, x: i64, y: i64) -> (i64, i64) {
        let (x, y) = ((x - self.dx).max(0), (y - self.dy).max(0));
        match self.size {
            Some((w, h)) => (x.min((w - 1).max(0)), y.min((h - 1).max(0))),
            None => (x, y),
        }
    }
}

/// Consecutive input of one kind for one browsing context, sent as one
/// `performActions`.
#[derive(Default)]
struct Batch {
    kind: Option<Source>,
    context: String,
    actions: Vec<Value>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Pointer,
    Wheel,
    Key,
}

impl Batch {
    /// Group events already aimed in the target context. Do not clamp these
    /// coordinates to the tab: a scrolled frame can start above or left of it.
    fn add(&mut self, event: &Input, context: &str) -> Option<(String, Value)> {
        let (source, actions) = match event {
            Input::Pointer { kind, x, y, button } => {
                let (x, y) = (x.round() as i64, y.round() as i64);
                let mut actions = vec![json!({ "type": "pointerMove", "x": x, "y": y })];
                match kind {
                    Pointer::Move => {}
                    Pointer::Down => {
                        actions.push(json!({ "type": "pointerDown", "button": button }))
                    }
                    Pointer::Up => actions.push(json!({ "type": "pointerUp", "button": button })),
                }
                (Source::Pointer, actions)
            }
            Input::Wheel {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let (x, y) = (x.round() as i64, y.round() as i64);
                (
                    Source::Wheel,
                    vec![json!({
                        "type": "scroll", "x": x, "y": y,
                        "deltaX": delta_x.round() as i64, "deltaY": delta_y.round() as i64,
                    })],
                )
            }
            // A key a remote page cannot be sent is dropped, joining nothing.
            Input::Key { down, key } => (
                Source::Key,
                vec![
                    json!({ "type": if *down { "keyDown" } else { "keyUp" }, "value": key_value(key)? }),
                ],
            ),
            _ => return self.finish(),
        };
        let flushed = if self.kind.is_some_and(|k| k != source) || self.context != context {
            self.finish()
        } else {
            None
        };
        self.kind = Some(source);
        self.context = context.to_string();
        self.actions.extend(actions);
        flushed
    }

    /// Where the keys being gathered go, while keys are.
    fn keys_to(&self) -> Option<&str> {
        (self.kind == Some(Source::Key)).then_some(self.context.as_str())
    }

    fn finish(&mut self) -> Option<(String, Value)> {
        let kind = self.kind.take()?;
        let actions = std::mem::take(&mut self.actions);
        let context = std::mem::take(&mut self.context);
        Some((
            context,
            match kind {
                // The ids the tool's own input uses: one mouse, one keyboard, so
                // hover state and held keys are the page's, not per-driver.
                Source::Pointer => json!([{
                    "type": "pointer", "id": "mouse",
                    "parameters": { "pointerType": "mouse" }, "actions": actions,
                }]),
                Source::Wheel => json!([{ "type": "wheel", "id": "wheel", "actions": actions }]),
                Source::Key => json!([{ "type": "key", "id": "keyboard", "actions": actions }]),
            },
        ))
    }
}

/// A DOM `KeyboardEvent.key` as WebDriver's key value, or `None` for keys a
/// remote page cannot be sent (dead keys, IME process keys, lock keys).
fn key_value(key: &str) -> Option<String> {
    if key == " " || key.chars().count() == 1 {
        return Some(key.to_string());
    }
    let lower = key.to_ascii_lowercase();
    match lower.as_str() {
        "unidentified" | "dead" | "process" | "capslock" | "numlock" | "scrolllock"
        | "altgraph" | "fn" | "fnlock" | "compose" => None,
        "os" => Some("\u{E03D}".to_string()),
        _ => crate::keys::named(&lower).map(String::from),
    }
}

// ----------------------------------------------------------------- observer

/// The page recorder as it is installed: sensitive fields as the agent's own
/// page reads judge them.
pub(crate) fn recorder_script() -> String {
    RECORDER.replace("__SENSITIVE__", crate::refs::SENSITIVE_FIELD)
}

/// Ready a freshly launched browser for viewers: the page recorder in every
/// realm, the events the viewer follows, and the task that turns them into
/// status changes and steps. Never fatal: a browser that cannot record can
/// still be driven and watched.
pub(crate) async fn attach(client: &bidi::Client, shared: &Arc<Shared>) {
    shared.launched();
    // Subscribed to the tap before the protocol, so nothing is missed.
    if let Some(events) = client.events() {
        tokio::spawn(observe(Arc::downgrade(shared), events));
    }
    for event in VIEWER_EVENTS {
        let _ = client
            .call("session.subscribe", json!({ "events": [event] }))
            .await;
    }
    let recorder = recorder_script();
    let _ = client
        .call(
            "script.addPreloadScript",
            json!({
                "functionDeclaration": recorder,
                "arguments": [{ "type": "channel", "value": { "channel": RECORDER_CHANNEL } }],
                "sandbox": RECORDER_SANDBOX,
            }),
        )
        .await;
}

async fn observe(shared: Weak<Shared>, mut events: broadcast::Receiver<Arc<Value>>) {
    // Frames are not tabs; only what a viewer could switch to is reported.
    // Each with its parent: a window a frame opens is the tab's doing.
    let mut frames: HashMap<String, String> = HashMap::new();
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if let Some(shared) = shared.upgrade() {
                    shared.changed();
                }
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        };
        let Some(shared) = shared.upgrade() else {
            break;
        };
        let params = &event["params"];
        let context = params["context"].as_str().unwrap_or_default();
        match event["method"].as_str().unwrap_or_default() {
            "browsingContext.contextCreated" => {
                if let Some(parent) = params["parent"].as_str() {
                    frames.insert(context.to_string(), parent.to_string());
                } else {
                    // Opened by a page (`window.open`, a link to a new
                    // window), not by the viewer or the agent.
                    if let Some(mut opener) = params["originalOpener"].as_str() {
                        for _ in 0..frames.len() {
                            match frames.get(opener) {
                                Some(parent) => opener = parent,
                                None => break,
                            }
                        }
                        shared.opened(context, opener);
                    }
                    shared.changed();
                }
            }
            "browsingContext.contextDestroyed" => {
                if frames.remove(context).is_none() {
                    shared.closed(context);
                    shared.changed();
                }
            }
            "browsingContext.navigationCommitted"
            | "browsingContext.load"
            | "browsingContext.fragmentNavigated"
            | "browsingContext.historyUpdated"
                if !frames.contains_key(context) =>
            {
                shared.changed();
                if let Some(url) = params["url"].as_str() {
                    let step = {
                        let mut state = shared.lock();
                        if state.recording {
                            state.trace.navigated(context, url, true)
                        } else {
                            state.trace.place(context, url);
                            None
                        }
                    };
                    if let Some(step) = step {
                        shared.record(step);
                    }
                }
            }
            // A load that failed after it began. Matched by the navigation's
            // id: a load abandoned for the human's next one fails too, and is
            // not it; and Firefox reports a normalised address.
            "browsingContext.navigationFailed" if !frames.contains_key(context) => {
                if let Some(navigation) = params["navigation"].as_str() {
                    let mut guard = shared.lock();
                    let state = &mut *guard;
                    match state
                        .trace
                        .waiting(context)
                        .filter(|step| step.navigation.as_deref() == Some(navigation))
                    {
                        Some(step) => {
                            step.details.insert("failed".into(), json!(LOAD_FAILED));
                        }
                        // Perhaps ahead of the reply that names its step.
                        None => {
                            state.failed_navigations.push_back(navigation.to_string());
                            if state.failed_navigations.len() > 16 {
                                state.failed_navigations.pop_front();
                            }
                        }
                    }
                }
            }
            "browsingContext.userPromptOpened" => {
                let kind = params["type"].as_str().unwrap_or("dialog");
                let message = clip(params["message"].as_str().unwrap_or_default(), VALUE_MAX);
                shared.record(Step::new(
                    "dialog",
                    format!("The page showed a {kind}: \"{message}\" (accepted)"),
                    [("message", json!(message))],
                ));
            }
            "script.message" if params["channel"] == RECORDER_CHANNEL => {
                if let Some(report) = params["data"]["value"]
                    .as_str()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    && let Some(step) = page_step(&report)
                {
                    let step = match params["source"]["context"].as_str() {
                        Some(context) => step.within(context),
                        None => step,
                    };
                    if report["top"] == true
                        && let (Some(url), Some(tab)) =
                            (report["url"].as_str(), params["source"]["context"].as_str())
                    {
                        // A route change the protocol did not announce.
                        let moved = {
                            let mut state = shared.lock();
                            state
                                .recording
                                .then(|| state.trace.navigated(tab, url, false))
                                .flatten()
                        };
                        if let Some(moved) = moved {
                            shared.record(moved);
                        }
                    }
                    shared.record(step);
                }
            }
            // Firefox turning away a cookie is its policy at work, not a bug.
            "log.entryAdded"
                if params["level"] == "error" && !cookie_refused(params["text"].as_str()) =>
            {
                let raw = params["text"].as_str().unwrap_or_default();
                let text = if params["type"] == "javascript" {
                    console_diagnostic(raw)
                } else {
                    clip(raw, VALUE_MAX)
                };
                if let Some(host) = shared.console_elsewhere(params) {
                    shared.record_elsewhere(&host, &text);
                    continue;
                }
                shared.record(Step::new(
                    "console",
                    format!("Console error: {text}"),
                    [("message", json!(text))],
                ));
            }
            "network.fetchError" if worth_telling(params) => {
                let request = &params["request"];
                let full = request["url"].as_str().unwrap_or_default();
                // A page the tab was going to is the human's way, whatever
                // its site: never folded among other sites' failures.
                // (A frame's document has a navigation id too, and is the
                // page's neighbour, not where the human was going.)
                let going = request["destination"] == "document";
                let url = clip(full, VALUE_MAX);
                let method = request["method"].as_str().unwrap_or("GET");
                let error = clip(params["errorText"].as_str().unwrap_or_default(), VALUE_MAX);
                let said = format!("{method} {url} ({error})");
                if going {
                    // Not a diagnostic: told whatever else the page said.
                    shared.record(Step::new(
                        "load_failed",
                        format!("Could not load {url} ({error})"),
                        [("url", json!(url)), ("error", json!(error))],
                    ));
                    continue;
                }
                if let Some(host) = shared.elsewhere(full) {
                    shared.record_elsewhere(&host, &said);
                    continue;
                }
                shared.record(Step::new(
                    "network",
                    format!("Request failed: {said}"),
                    [("url", json!(url)), ("error", json!(error))],
                ));
            }
            _ => {}
        }
    }
    // The connection is gone: the browser is not running any more.
    if let Some(shared) = shared.upgrade() {
        shared.changed();
    }
}

/// What the page or its neighbours said went wrong, as opposed to what the
/// human or the browser did.
fn diagnostic(kind: &str) -> bool {
    matches!(kind, "console" | "network" | "elsewhere")
}

/// The diagnostics [`MAX_DIAGNOSTICS`] bounds: a step each. (What failed on
/// other sites is one step however much did; a page that would not load is
/// the human's way, not a diagnostic.)
fn allowanced(kind: &str) -> bool {
    matches!(kind, "console" | "network")
}

/// Whether a step may be recorded now: a human in control and private mode
/// off. What private mode drops is counted for the note its end leaves when
/// `counted`: a step the human took, not telemetry failing beside it.
fn admit(state: &mut State, counted: bool) -> bool {
    if !state.recording {
        return false;
    }
    if state.private {
        if counted {
            state.unrecorded += 1;
        }
        return false;
    }
    true
}

/// Firefox puts the status at the end of its English cross-origin read error, after
/// the entire resource URL. Keep what it actually reported ahead of the clip;
/// the target's path and query need not be in the handback at all.
fn console_diagnostic(text: &str) -> String {
    const CORS: &str = "Cross-Origin Request Blocked: The Same Origin Policy disallows reading the remote resource at ";
    let Some(resource) = text.strip_prefix(CORS) else {
        return clip(text, VALUE_MAX);
    };
    let (url, detail) = resource.split_once(". (Reason: ").unwrap_or((resource, ""));
    let status_field = detail.rsplit_once("). Status code: ");
    // A no-status notice ends in `).`, even if a header inside the reason
    // contains the delimiter. Firefox’s literal `(null).` is also a status field.
    let (reason, code) = if let Some(reason) = detail.strip_suffix(").")
        && !status_field.is_some_and(|(_, code)| code == "(null).")
    {
        (reason, "")
    } else {
        status_field.unwrap_or((detail, ""))
    };
    let code = code.trim();
    let code = code.strip_suffix('.').unwrap_or(code);
    let status = code
        .parse::<u16>()
        .ok()
        .filter(|n| code.len() == 3 && (100..=599).contains(n));
    let status = status.map_or_else(
        || "HTTP status unknown".into(),
        |n| format!("reported HTTP {n}"),
    );
    let mut notice = format!("Cross-Origin Request Blocked ({status})");
    if let Some(host) = host_of(url) {
        notice.push_str(&format!(" on {}", clip(&host, 64)));
    }
    if !reason.is_empty() {
        notice.push_str(": ");
        notice.push_str(reason);
    }
    clip(&notice, VALUE_MAX)
}

/// Firefox's notice that it refused a cookie, in its own wording.
fn cookie_refused(text: Option<&str>) -> bool {
    text.is_some_and(|text| text.starts_with("Cookie ") && text.contains(" has been rejected"))
}

/// At most this many hosts are named in the step about other sites; the
/// rest are counted together.
const ELSEWHERE_HOSTS: usize = 8;

/// One more failure at `host`, in the step about other sites. The first
/// thing each named host said is kept, so a site's own script served from
/// an asset domain still says what broke.
fn count_elsewhere(step: &mut Step, host: &str, example: &str) {
    let mut sites = match step.details.remove("sites") {
        Some(Value::Object(sites)) => sites,
        _ => Map::new(),
    };
    let key = if sites.contains_key(host) || sites.len() < ELSEWHERE_HOSTS {
        host
    } else {
        "other hosts"
    };
    if key == host {
        let mut examples = match step.details.remove("first") {
            Some(Value::Object(examples)) => examples,
            _ => Map::new(),
        };
        examples
            .entry(host.to_string())
            .or_insert_with(|| json!(clip(example, VALUE_MAX)));
        step.details.insert("first".into(), Value::Object(examples));
    }
    let count = sites.get(key).and_then(Value::as_u64).unwrap_or(0) + 1;
    sites.insert(key.to_string(), json!(count));
    // Most failures first, the hosts not named last.
    let mut counted: Vec<(&String, u64)> = sites
        .iter()
        .map(|(host, count)| (host, count.as_u64().unwrap_or(0)))
        .collect();
    counted.sort_by_key(|&(host, count)| (host == "other hosts", std::cmp::Reverse(count), host));
    let listed: Vec<String> = counted
        .into_iter()
        .map(|(host, count)| format!("{host} \u{d7}{count}"))
        .collect();
    step.summary = format!(
        "Requests or scripts on other sites failed: {}",
        listed.join(", ")
    );
    step.details.insert("sites".into(), Value::Object(sites));
}

/// What Firefox's page for an address it could not load says went wrong:
/// `about:neterror?e=connectionFailure&u=…` is "the page did not load
/// (connectionFailure)".
fn error_page(url: &str) -> Option<String> {
    let query = url
        .strip_prefix("about:neterror")
        .or_else(|| url.strip_prefix("about:certerror"))?;
    let reason = query
        .trim_start_matches('?')
        .split('&')
        .find_map(|pair| pair.strip_prefix("e="))
        .filter(|reason| !reason.is_empty() && reason.chars().all(|c| c.is_ascii_alphanumeric()));
    Some(match reason {
        Some(reason) => format!("{LOAD_FAILED} ({reason})"),
        None => LOAD_FAILED.to_string(),
    })
}

/// The host of an absolute address, lowercased, without port or user.
fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#', ' ', '\'', '"']).next()?;
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next()?,
        None => host.split(':').next()?,
    };
    (!host.is_empty()).then(|| host.trim_end_matches('.').to_ascii_lowercase())
}

/// The site a host belongs to, near enough without the public suffix list:
/// its last two labels, or three under a common second-level suffix such as
/// `co.uk`. An address or a single label is its own site.
fn site_of(host: &str) -> String {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return host.to_string();
    }
    let labels: Vec<&str> = host.split('.').collect();
    let under_second_level = matches!(
        labels.as_slice(),
        [_, .., second, top] if top.len() == 2
            && matches!(*second, "co" | "com" | "net" | "org" | "gov" | "ac" | "edu" | "ne" | "or" | "go")
    );
    let keep = if under_second_level { 3 } else { 2 };
    labels[labels.len().saturating_sub(keep)..].join(".")
}

/// Whether a failed request says something about the page. Not one the
/// browser abandoned because the page was left, reloaded or stopped
/// (`NS_BINDING_ABORTED`), nor a beacon or ping, telemetry sent on the way
/// out that nobody waits for: Firefox gives a beacon no initiator type and
/// no destination.
fn worth_telling(params: &Value) -> bool {
    let request = &params["request"];
    let beacon = match request["initiatorType"].as_str() {
        Some(kind) => matches!(kind, "beacon" | "ping"),
        None => request["destination"] == "" && request["method"] == "POST",
    };
    params["errorText"] != "NS_BINDING_ABORTED" && !beacon
}

/// A page recorder report as a step, or `None` for one that says nothing.
fn page_step(report: &Value) -> Option<Step> {
    let kind = report["kind"].as_str()?;
    let target = report["target"]
        .as_str()
        .map(|t| clip(t, VALUE_MAX))
        .unwrap_or_else(|| "the page".to_string());
    let frame = (report["top"] != true)
        .then(|| report["url"].as_str().map(|u| clip(u, VALUE_MAX)))
        .flatten();
    let at = match (report["x"].as_i64(), report["y"].as_i64()) {
        (Some(x), Some(y)) => Some((x, y)),
        _ => None,
    };
    let quoted = |value: &str| serde_json::to_string(value).unwrap_or_default();
    let value = report["value"].as_str().map(|v| clip(v, VALUE_MAX));
    let sensitive = report["sensitive"] == true;
    let summary = match kind {
        "click" => format!("Clicked {target}"),
        "dblclick" => format!("Double-clicked {target}"),
        "contextmenu" => format!("Right-clicked {target}"),
        "input" if sensitive => format!(
            "Typed into {target} ({} characters, sensitive, not recorded)",
            report["length"].as_u64().unwrap_or(0)
        ),
        "input" => match value.as_deref() {
            Some("") => format!("Cleared {target}"),
            Some(v) => format!("Typed {} into {target}", quoted(v)),
            None => format!("Edited {target}"),
        },
        "change" => match (report["checked"].as_bool(), value.as_deref()) {
            (Some(true), _) => format!("Checked {target}"),
            (Some(false), _) => format!("Unchecked {target}"),
            (None, Some(v)) => format!("Set {target} to {}", quoted(v)),
            (None, None) => format!("Changed {target}"),
        },
        "key" => {
            let key = report["key"].as_str()?;
            if report["target"].is_string() {
                format!("Pressed {key} in {target}")
            } else {
                format!("Pressed {key}")
            }
        }
        "submit" => format!("Submitted {target}"),
        "scroll" => {
            let (x, y) = at.unwrap_or((0, 0));
            if report["target"].is_string() {
                format!("Scrolled {target} to ({x}, {y})")
            } else {
                format!("Scrolled the page to ({x}, {y})")
            }
        }
        _ => return None,
    };
    let summary = match &frame {
        Some(url) => format!("{summary} (in a frame at {url})"),
        None => summary,
    };
    let mut details: Vec<(&str, Value)> = vec![];
    if report["target"].is_string() {
        details.push(("target", json!(target)));
    }
    if let Some(selector) = report["selector"].as_str() {
        details.push(("selector", json!(clip(selector, VALUE_MAX))));
    }
    if !sensitive && let Some(v) = value {
        details.push(("value", json!(v)));
    }
    if sensitive {
        details.push(("sensitive", json!(true)));
    }
    if let Some(checked) = report["checked"].as_bool() {
        details.push(("checked", json!(checked)));
    }
    if let Some(key) = report["key"].as_str() {
        details.push(("key", json!(key)));
    }
    if let Some((x, y)) = at {
        details.push(("x", json!(x)));
        details.push(("y", json!(y)));
    }
    if let Some(url) = frame {
        details.push(("frame", json!(url)));
    }
    Some(Step::new(kind, summary, details))
}

// ------------------------------------------------------------------ helpers

/// Top-level tabs with their titles. A title the page will not give within a
/// moment is left empty rather than holding the status up.
async fn tabs(client: &bidi::Client) -> Vec<Tab> {
    let Ok(tree) = client
        .call_within(
            "browsingContext.getTree",
            json!({ "maxDepth": 0 }),
            Duration::from_secs(3),
        )
        .await
    else {
        return Vec::new();
    };
    let listed: Vec<(String, String)> = tree["contexts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tab| {
            Some((
                tab["context"].as_str()?.to_string(),
                tab["url"].as_str().unwrap_or_default().to_string(),
            ))
        })
        .collect();
    let titles: Vec<_> = listed
        .iter()
        .map(|(id, _)| {
            let client = client.clone();
            let id = id.clone();
            tokio::spawn(async move {
                client
                    .call_within(
                        "script.evaluate",
                        json!({
                            "expression": "document.title",
                            "target": { "context": id },
                            "awaitPromise": false,
                        }),
                        Duration::from_millis(500),
                    )
                    .await
                    .ok()
                    .and_then(|r| r["result"]["value"].as_str().map(String::from))
                    .unwrap_or_default()
            })
        })
        .collect();
    let mut out = Vec::new();
    for ((id, url), title) in listed.into_iter().zip(titles) {
        out.push(Tab {
            id,
            url,
            title: clip(&title.await.unwrap_or_default(), 200),
        });
    }
    out
}

/// Where a tab is, asked with a short bound: a page that will not answer must
/// not hold up a change of control or the human's message.
async fn location(client: &bidi::Client, context: &str) -> Option<(String, String)> {
    tokio::time::timeout(Duration::from_secs(2), crate::location(client, context))
        .await
        .ok()
        .flatten()
}

/// A JavaScript string literal.
fn js(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
}

fn clip(value: &str, max: usize) -> String {
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if value.chars().count() <= max {
        return value;
    }
    let mut out: String = value.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Width and height from a JPEG's start-of-frame marker.
fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut i = 2;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xFF {
            return None;
        }
        let marker = bytes[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        let len = usize::from(u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]));
        // Baseline, extended, progressive and lossless frames all carry the size.
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            let h = u16::from_be_bytes([*bytes.get(i + 5)?, *bytes.get(i + 6)?]);
            let w = u16::from_be_bytes([*bytes.get(i + 7)?, *bytes.get(i + 8)?]);
            return Some((u32::from(w), u32::from(h)));
        }
        i += 2 + len;
    }
    None
}

#[cfg(test)]
mod tests;
