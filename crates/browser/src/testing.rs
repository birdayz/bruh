//! A Firefox that is not one, for tests that need a launched browser and
//! cannot have a real one — the live viewer (RFC 0026) above all, whose every
//! path runs through a launch, a chrome context and events a page causes.
//! Built only with the `test-support` feature.
//!
//! Two halves, as in `tests/driven.rs`. A shell script stands in for the
//! binary: it records how it was launched and announces a BiDi port on stderr
//! the way Firefox does, so the real launch, port discovery and process
//! ownership all run. An in-process server speaks the server half of RFC 6455
//! and enough WebDriver BiDi for a launch, the agent's screenshot and click,
//! and everything a viewer asks. It records every command, can hold a reply
//! back, and pushes the events a page and its human would cause.
//!
//! Loopback only, nothing installed. What this cannot prove is that Firefox
//! agrees with these shapes: that is `tests/live_firefox.rs`, with a real one.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};

use crate::Browser;

/// Firefox's chrome context, as reported to a browser launched with system
/// access and to no other.
pub const CHROME: &str = "chrome-1";

/// Every capture as `image/png`: a real 1x1 PNG, so the decode, the file
/// written and the size read from it are the real ones.
pub const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNgYAAAAAMAAWgmWQ0AAAAASUVORK5CYII=";

/// Every capture as `image/jpeg`: a real baseline JPEG of [`JPEG_SIZE`], so a
/// viewer frame's size comes from its start-of-frame marker.
pub const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDABALDA4MChAODQ4SERATGCgaGBYWGDEjJR0oOjM9PDkzODdASFxOQERXRTc4UG1RV19iZ2hnPk1xeXBkeFxlZ2P/2wBDARESEhgVGC8aGi9jQjhCY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2P/wAARCAAKABADASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAX/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/8QAFQEBAQAAAAAAAAAAAAAAAAAAAQX/xAAUEQEAAAAAAAAAAAAAAAAAAAAA/9oADAMBAAIRAxEAPwCQAUV//9k=";
pub const JPEG_SIZE: (u32, u32) = (16, 10);

/// What the stream manager's `start` answers: an offer with a candidate on
/// every interface, as Firefox's has, a container bridge's first.
pub const OFFER: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\n\
a=candidate:0 1 UDP 2122252543 172.17.0.1 50000 typ host\r\n\
a=candidate:1 1 UDP 2122187007 100.64.0.7 50001 typ host\r\n\
a=candidate:2 1 TCP 2105524479 100.64.0.7 9 typ host tcptype active\r\n\
a=candidate:1 2 UDP 2122187006 100.64.0.7 50002 typ host\r\n\
a=candidate:3 1 UDP 2122121471 127.0.0.1 50003 typ host\r\n";

/// The longest address a recording keeps, in characters, the ellipsis that
/// says it was clipped included.
pub const URL_MAX: usize = crate::live::URL_MAX;

/// The longest anything else a recording keeps from a page may be — a title,
/// a message, a value — in characters, the ellipsis included.
pub const VALUE_MAX: usize = crate::live::VALUE_MAX;

/// The page recorder exactly as a watchable browser installs it, for tests
/// that run it outside Firefox.
pub fn recorder_script() -> String {
    crate::live::recorder_script()
}

/// What decides a field is sensitive, shared by the recorder and the agent's
/// own reads of a page: a script defining `sensitiveField(el)` and
/// `safeText(root)`, to run outside Firefox.
pub fn sensitive_field_script() -> &'static str {
    crate::refs::SENSITIVE_FIELD
}

/// The question the viewer asks a page after a click: an expression whose
/// value is whether focus is somewhere to type, or the frame to ask next.
pub fn editable_focus_script() -> &'static str {
    crate::live::EDITABLE_FOCUS
}

/// The question asked of a page about a point, `(x, y)` in its viewport: an
/// expression whose value is the cross-origin frame there, with the point in
/// the frame's own coordinates, or nothing to follow. Answer it with
/// [`FakeFirefox::answer`] to put a frame there.
pub fn cross_frame_script(x: i64, y: i64) -> String {
    crate::refs::cross_frame_at(x, y)
}

/// Whether a frame allowed its wheel turn to pass to the parent.
pub fn wheel_end_script() -> &'static str {
    crate::live::WHEEL_END
}

/// The scroll attempt in the document surrounding a frame, in its coordinates.
pub fn chain_wheel_script(x: i64, y: i64, dx: i64, dy: i64) -> String {
    crate::live::chain_wheel(x, y, dx, dy)
}

pub fn focus_text_script(ref_name: &str) -> anyhow::Result<String> {
    crate::refs::focus_text(ref_name, crate::refs::TextSelection::All)
}

/// Page-side scripts exposed for QuickJS tests of `__bruhInjectedSecrets`
/// redaction across `focus_secret_text`, `read_page`, `page_text`, and `text_value`.
pub fn focus_secret_text_script(ref_name: &str) -> anyhow::Result<String> {
    crate::refs::focus_secret_text(ref_name, crate::refs::TextSelection::All)
}

pub fn read_page_script() -> String {
    crate::refs::read_page(crate::refs::Scope::Page, crate::refs::MAX_ELEMENTS)
}

pub fn page_text_script() -> String {
    crate::refs::page_text()
}

pub fn text_value_script(ref_name: &str) -> anyhow::Result<String> {
    crate::refs::text_value(ref_name)
}

/// The stand-in for the binary. It finds its directory through `--profile`:
/// a launch clones the base profile beside itself, so the clone's parent is
/// the base's, where the test left the port. Each launch appends one line of
/// arguments there, separated by US (0x1f), which no path contains.
const SCRIPT: &str = r#"#!/bin/sh
profile=""
previous=""
for arg in "$@"; do
  if [ "$previous" = "--profile" ]; then profile="$arg"; fi
  previous="$arg"
done
printf '%s\037' "$@" >> "$profile/../argv"
printf '\n' >> "$profile/../argv"
printf '%s\n' "${MOZ_REMOTE_ALLOW_SYSTEM_ACCESS:-}" >> "$profile/../system-access"
port=$(cat "$profile/../port" 2>/dev/null)
if [ -z "$port" ]; then
  echo "fake firefox: no port file beside $profile" >&2
  exit 9
fi
echo "1761000000000	RemoteAgent	WebDriver BiDi listening on ws://127.0.0.1:$port" >&2
exec sleep 300
"#;

/// The stand-in's path, written at most once per process.
///
/// Never rewritten while anything may run it: `execve` fails with `ETXTBSY`
/// on a file open for writing anywhere, and a child forked while a test writes
/// holds exactly such a handle until it execs. Named for its content and moved
/// into place whole, beside the test binary, so test binaries running at once
/// share one finished file and different checkouts never share a wrong one.
pub fn binary() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let mut hasher = std::hash::DefaultHasher::new();
        SCRIPT.hash(&mut hasher);
        let dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);
        let path = dir.join(format!("bruh-fake-firefox-{:016x}", hasher.finish()));
        if std::fs::read_to_string(&path).ok().as_deref() != Some(SCRIPT) {
            let staging = dir.join(format!(".bruh-fake-firefox-{}", std::process::id()));
            bruh_testkit::write_executable(&staging, SCRIPT, 0o755);
            std::fs::rename(&staging, &path).expect("put the fake firefox in place");
        }
        path
    })
}

/// Where a context's focus is, as a page answers the viewer.
#[derive(Clone, Debug)]
pub enum Focus {
    /// On an element that takes typing, or on one that does not.
    Editable(bool),
    /// In this frame's context, to be asked there.
    Frame(String),
    /// The context will not run the question.
    Unreadable,
}

/// A command the browser sent.
#[derive(Clone, Debug)]
pub struct Call {
    pub method: String,
    pub params: Value,
}

/// The fake's BiDi side, and the directory its stand-in launches from.
pub struct FakeFirefox {
    dir: PathBuf,
    _owned: Option<tempfile::TempDir>,
    state: Arc<Mutex<State>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for FakeFirefox {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// A reply held back until a test lets it go.
pub struct Held(Arc<Hold>);

struct Hold {
    arrived: Notify,
    release: Notify,
}

impl Held {
    /// Once the held command has been sent.
    pub async fn arrived(&self) {
        self.0.arrived.notified().await;
    }

    /// Send its reply.
    pub fn release(&self) {
        self.0.release.notify_one();
    }
}

#[derive(Default)]
struct State {
    dir: PathBuf,
    calls: Vec<Call>,
    tabs: Vec<Page>,
    /// Tabs ever opened, for fresh ids: a closed tab's id is never reused.
    opened: usize,
    failing: HashSet<String>,
    /// Expression fragments whose evaluation throws, and what it throws.
    throwing: Vec<(String, String)>,
    /// The `RemoteValue` an exact expression evaluates to.
    answers: HashMap<String, Value>,
    fragment_answers: Vec<(String, Value)>,
    /// The stream manager script installed in the chrome context, whose
    /// methods are the only ones a call may name.
    manager: Option<String>,
    /// Where each context's focus is, as the viewer asks after a click.
    focus: HashMap<String, Focus>,
    /// The contexts asked where focus is, in order.
    focus_asked: Vec<String>,
    holds: Vec<(String, Arc<Hold>)>,
    /// The connected browser's queue. Replies and pushed events share it, so
    /// they arrive in the order they were made, as Firefox's do.
    outbox: Option<mpsc::UnboundedSender<Out>>,
}

struct Page {
    id: String,
    url: String,
    title: String,
}

enum Out {
    Text(String),
    HangUp,
}

/// The id the fake gives a navigation to `url`: one per address, so a test
/// can name the navigation a failure belongs to.
fn navigation_id(url: &str) -> String {
    format!("nav:{url}")
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    // A test that panicked holding it has already failed; do not fail others.
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl FakeFirefox {
    /// A fake in a directory of its own, launched by [`FakeFirefox::browser`].
    pub async fn start() -> FakeFirefox {
        let owned = tempfile::tempdir().expect("a directory for the fake firefox");
        let mut fake = Self::serve(owned.path()).await;
        fake._owned = Some(owned);
        fake
    }

    /// A fake for any browser whose base profile is a directory directly in
    /// `dir`: the stand-in finds the port, and leaves its arguments, there.
    /// One tab, `tab-1`, at `about:blank`.
    pub async fn serve(dir: &Path) -> FakeFirefox {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake BiDi port");
        let port = listener.local_addr().expect("a bound port").port();
        std::fs::write(dir.join("port"), port.to_string()).expect("write the port file");
        let state = Arc::new(Mutex::new(State {
            dir: dir.to_path_buf(),
            tabs: vec![Page {
                id: "tab-1".into(),
                url: "about:blank".into(),
                title: String::new(),
            }],
            opened: 1,
            ..State::default()
        }));
        let server = tokio::spawn(accept(listener, state.clone()));
        FakeFirefox {
            dir: dir.to_path_buf(),
            _owned: None,
            state,
            server,
        }
    }

    /// A browser that launches this fake: headless, 1280x800, its profile and
    /// screenshots here. Without a catalog, as a terminal session has it.
    pub fn browser(&self) -> Browser {
        Browser::at(binary().to_path_buf())
            .with_profile(self.dir.join("profile"))
            .with_shots_in(self.shots())
            .with_viewport(1280, 800)
            .with_headless(true)
    }

    /// Where [`FakeFirefox::browser`] keeps its screenshots.
    pub fn shots(&self) -> PathBuf {
        self.dir.join("shots")
    }

    /// The arguments of every launch so far, oldest first.
    pub fn launches(&self) -> Vec<Vec<String>> {
        launches(&self.dir)
    }

    /// Per launch, oldest first, whether it was started with
    /// `MOZ_REMOTE_ALLOW_SYSTEM_ACCESS=1`.
    pub fn system_access_launches(&self) -> Vec<bool> {
        system_access(&self.dir)
    }

    /// The `user.js` launch `n` (0-based) was started with, read from its
    /// profile clone: there while that browser runs, gone once it closes.
    pub fn launched_prefs(&self, n: usize) -> Option<String> {
        let launch = self.launches().into_iter().nth(n)?;
        let at = launch.iter().position(|arg| arg == "--profile")?;
        std::fs::read_to_string(Path::new(launch.get(at + 1)?).join("user.js")).ok()
    }

    // ------------------------------------------------------------- the pages

    /// Put `tab` at `url` with `title`, opening it if it is not open.
    pub fn set_page(&self, tab: &str, url: &str, title: &str) {
        let mut state = lock(&self.state);
        match state.tabs.iter_mut().find(|p| p.id == tab) {
            Some(page) => {
                page.url = url.into();
                page.title = title.into();
            }
            None => state.tabs.push(Page {
                id: tab.into(),
                url: url.into(),
                title: title.into(),
            }),
        }
    }

    /// Open another tab, as a page's link might: its id.
    pub fn open_tab(&self, url: &str, title: &str) -> String {
        let id = {
            let mut state = lock(&self.state);
            state.opened += 1;
            format!("tab-{}", state.opened)
        };
        self.set_page(&id, url, title);
        id
    }

    /// Open a window from `opener`, a tab or a frame in one, as a page's
    /// `window.open` does, and say so as Firefox does: its id.
    pub fn window_opened(&self, opener: &str, url: &str, title: &str) -> String {
        let id = self.open_tab(url, title);
        self.push(
            "browsingContext.contextCreated",
            json!({
                "context": id, "parent": null, "url": url,
                "children": null, "userContext": "default", "originalOpener": opener,
            }),
        );
        id
    }

    /// Open tabs, in order.
    pub fn tabs(&self) -> Vec<String> {
        lock(&self.state)
            .tabs
            .iter()
            .map(|p| p.id.clone())
            .collect()
    }

    // ---------------------------------------------------------- misbehaving

    /// Answer every `method` with a protocol error, or stop doing so.
    pub fn fail(&self, method: &str, failing: bool) {
        let mut state = lock(&self.state);
        if failing {
            state.failing.insert(method.into());
        } else {
            state.failing.remove(method);
        }
    }

    /// Put `context`'s focus somewhere: what the viewer learns after a click
    /// there. A tab not told says nothing editable has it.
    pub fn set_focus(&self, context: &str, focus: Focus) {
        lock(&self.state).focus.insert(context.into(), focus);
    }

    /// Make every evaluation of an expression containing `part` throw
    /// `message`, as a script failing in Firefox does.
    pub fn throw(&self, part: &str, message: &str) {
        lock(&self.state)
            .throwing
            .push((part.into(), message.into()));
    }

    /// Make `expression`, exactly, evaluate to `result`: a BiDi `RemoteValue`,
    /// as a caller's own `eval` script would in Firefox.
    pub fn answer(&self, expression: &str, result: Value) {
        lock(&self.state).answers.insert(expression.into(), result);
    }

    /// Answer a generated expression identified by a fixed fragment.
    pub fn answer_containing(&self, fragment: &str, result: Value) {
        lock(&self.state)
            .fragment_answers
            .push((fragment.into(), result));
    }

    /// Hold the reply to the next `method` until released, answering other
    /// commands meanwhile: an action in flight for as long as a test needs.
    pub fn hold(&self, method: &str) -> Held {
        let hold = Arc::new(Hold {
            arrived: Notify::new(),
            release: Notify::new(),
        });
        lock(&self.state).holds.push((method.into(), hold.clone()));
        Held(hold)
    }

    /// Close the connection from Firefox's side, as a closed window or a
    /// crash does. The process stays until the browser lets it go.
    pub fn hang_up(&self) {
        if let Some(outbox) = lock(&self.state).outbox.take() {
            let _ = outbox.send(Out::HangUp);
        }
    }

    // ------------------------------------------------------------ what it saw

    pub fn calls(&self) -> Vec<Call> {
        lock(&self.state).calls.clone()
    }

    pub fn methods(&self) -> Vec<String> {
        lock(&self.state)
            .calls
            .iter()
            .map(|c| c.method.clone())
            .collect()
    }

    /// The params of every `method` sent, in order.
    pub fn params_of(&self, method: &str) -> Vec<Value> {
        lock(&self.state)
            .calls
            .iter()
            .filter(|c| c.method == method)
            .map(|c| c.params.clone())
            .collect()
    }

    pub fn count(&self, method: &str) -> usize {
        self.params_of(method).len()
    }

    /// Every context the viewer asked where focus is after a click, in order:
    /// a tab, then any frame focus led it into.
    pub fn focus_asked(&self) -> Vec<String> {
        lock(&self.state).focus_asked.clone()
    }

    /// Every expression evaluated in `context`, in order.
    pub fn evaluated_in(&self, context: &str) -> Vec<String> {
        self.params_of("script.evaluate")
            .into_iter()
            .filter(|p| p["target"]["context"] == context)
            .filter_map(|p| p["expression"].as_str().map(String::from))
            .collect()
    }

    /// The channel the page recorder was installed with, if it was.
    pub fn recorder_channel(&self) -> Option<String> {
        self.params_of("script.addPreloadScript")
            .iter()
            .rev()
            .find_map(|p| {
                let argument = &p["arguments"][0];
                (argument["type"] == "channel")
                    .then(|| argument["value"]["channel"].as_str().map(String::from))
                    .flatten()
            })
    }

    // -------------------------------------------------------------- events

    /// Send an event, as Firefox does: unasked, between any two replies.
    pub fn push(&self, method: &str, params: Value) {
        let event = json!({ "type": "event", "method": method, "params": params });
        let outbox = lock(&self.state)
            .outbox
            .clone()
            .expect("no browser is connected to the fake");
        let _ = outbox.send(Out::Text(event.to_string()));
    }

    /// A page recorder's report from `tab`, on the channel the recorder was
    /// given when installed — so a recorder and a host that disagree on it
    /// fail here as they would in Firefox.
    pub fn report(&self, tab: &str, report: Value) {
        let channel = self
            .recorder_channel()
            .expect("no page recorder was installed: is the browser watchable (given a catalog)?");
        self.message(&channel, tab, &report.to_string());
    }

    /// A `script.message` on any channel.
    pub fn message(&self, channel: &str, tab: &str, value: &str) {
        self.push(
            "script.message",
            json!({
                "channel": channel,
                "data": { "type": "string", "value": value },
                "source": { "realm": format!("realm-{tab}"), "context": tab },
            }),
        );
    }

    pub fn load(&self, context: &str, url: &str) {
        self.push(
            "browsingContext.load",
            json!({
                "context": context, "navigation": navigation_id(url), "timestamp": 0, "url": url,
            }),
        );
    }

    /// A load that began and then failed: an unreachable host, or one
    /// abandoned for a newer navigation. It carries the id `navigate` gave
    /// the navigation to `url`, and the address as Firefox reports it:
    /// normalised, so not the one asked for.
    pub fn navigation_failed(&self, context: &str, url: &str) {
        self.push(
            "browsingContext.navigationFailed",
            json!({
                "context": context, "navigation": navigation_id(url), "timestamp": 0,
                "url": format!("{url}/"),
            }),
        );
    }

    /// A tab, or with a `parent` a frame, came into being.
    pub fn context_created(&self, context: &str, parent: Option<&str>, url: &str) {
        self.push(
            "browsingContext.contextCreated",
            json!({
                "context": context, "parent": parent, "url": url,
                "children": null, "userContext": "default", "originalOpener": null,
            }),
        );
    }

    /// Close `tab` from Firefox's side — the human in its window, or the
    /// page itself — and say so, as Firefox does.
    pub fn close_tab(&self, tab: &str) {
        lock(&self.state).tabs.retain(|p| p.id != tab);
        self.push(
            "browsingContext.contextDestroyed",
            json!({ "context": tab, "parent": null, "url": "about:blank", "children": null }),
        );
    }

    /// A console entry from `tab` at `level`.
    pub fn console(&self, tab: &str, level: &str, text: &str) {
        self.push(
            "log.entryAdded",
            json!({
                "type": "console", "method": level, "level": level, "text": text,
                "args": [], "timestamp": 0,
                "source": { "realm": format!("realm-{tab}"), "context": tab },
            }),
        );
    }

    /// An error delivered by Firefox’s error listener, not the page’s Console API.
    pub fn javascript_error(&self, tab: &str, text: &str) {
        self.push(
            "log.entryAdded",
            json!({
                "type": "javascript", "level": "error", "text": text, "timestamp": 0,
                "source": { "realm": format!("realm-{tab}"), "context": tab },
            }),
        );
    }

    pub fn fetch_error(&self, tab: &str, method: &str, url: &str, error: &str) {
        self.request_failed(
            tab,
            json!({ "request": "request-1", "url": url, "method": method }),
            error,
        );
    }

    /// A request of any shape that failed: Firefox says what started it
    /// (`initiatorType`) and what it was for (`destination`), or nothing.
    pub fn request_failed(&self, tab: &str, request: Value, error: &str) {
        self.push(
            "network.fetchError",
            json!({
                "context": tab, "navigation": null, "redirectCount": 0, "timestamp": 0,
                "isBlocked": false, "errorText": error, "request": request,
            }),
        );
    }

    /// The same, for the document a navigation was fetching: Firefox gives the
    /// request that navigation's id, as [`FakeFirefox::load`] and
    /// [`FakeFirefox::navigation_failed`] carry for the same address.
    pub fn navigation_request_failed(&self, tab: &str, request: Value, error: &str) {
        let url = request["url"].as_str().unwrap_or_default();
        self.push(
            "network.fetchError",
            json!({
                "context": tab, "navigation": navigation_id(url), "redirectCount": 0,
                "timestamp": 0, "isBlocked": false, "errorText": error, "request": request,
            }),
        );
    }

    /// A navigation's document committed: it has arrived, though its images
    /// may hold `load` back for long after.
    pub fn committed(&self, context: &str, url: &str) {
        self.push(
            "browsingContext.navigationCommitted",
            json!({
                "context": context, "navigation": navigation_id(url), "timestamp": 0, "url": url,
            }),
        );
    }

    /// The page changed its own address without loading: `pushState` or
    /// `replaceState`.
    pub fn history_updated(&self, context: &str, url: &str) {
        self.push(
            "browsingContext.historyUpdated",
            json!({ "context": context, "timestamp": 0, "url": url }),
        );
    }

    /// A dialog the page opened in `tab`: `alert`, `confirm`, `prompt`.
    pub fn prompt(&self, tab: &str, kind: &str, message: &str) {
        self.push(
            "browsingContext.userPromptOpened",
            json!({ "context": tab, "type": kind, "message": message, "handler": "ignore" }),
        );
    }
}

/// Per launch, whether it was started with `MOZ_REMOTE_ALLOW_SYSTEM_ACCESS=1`.
fn system_access(dir: &Path) -> Vec<bool> {
    std::fs::read_to_string(dir.join("system-access"))
        .unwrap_or_default()
        .lines()
        .map(|value| value == "1")
        .collect()
}

fn launches(dir: &Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(dir.join("argv"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            line.split('\u{1f}')
                .filter(|arg| !arg.is_empty())
                .map(String::from)
                .collect()
        })
        .collect()
}

impl State {
    /// Record a command; its reply, and the hold on it if there is one.
    fn take(&mut self, command: &Value) -> (String, Option<Arc<Hold>>) {
        let id = command["id"].clone();
        let method = command["method"].as_str().unwrap_or_default().to_string();
        let params = command["params"].clone();
        self.calls.push(Call {
            method: method.clone(),
            params: params.clone(),
        });
        let held = self
            .holds
            .iter()
            .position(|(m, _)| *m == method)
            .map(|at| self.holds.remove(at).1);
        let reply = if self.failing.contains(&method) {
            Err(("unknown error", format!("{method} failed in the fake")))
        } else {
            self.answer(&method, &params)
        };
        let reply = match reply {
            Ok(result) => json!({ "type": "success", "id": id, "result": result }),
            Err((error, message)) => {
                json!({ "type": "error", "id": id, "error": error, "message": message })
            }
        };
        (reply.to_string(), held)
    }

    fn answer(&mut self, method: &str, params: &Value) -> Result<Value, (&'static str, String)> {
        let context = params["context"].as_str().unwrap_or_default();
        Ok(match method {
            "session.new" => json!({ "sessionId": "fake", "capabilities": {} }),
            "browsingContext.getTree" if params["moz:scope"] == "chrome" => {
                // Firefox lets BiDi near its chrome only when launched to.
                if !self.system_access() {
                    return Err((
                        "invalid argument",
                        "chrome contexts need MOZ_REMOTE_ALLOW_SYSTEM_ACCESS=1".into(),
                    ));
                }
                json!({ "contexts": [{
                    "context": CHROME, "url": "chrome://browser/content/browser.xhtml",
                    "children": [], "parent": null,
                }] })
            }
            "browsingContext.getTree" => json!({
                "contexts": self.tabs.iter().map(|p| json!({
                    "context": p.id, "url": p.url, "children": [], "parent": null,
                })).collect::<Vec<_>>(),
            }),
            "browsingContext.create" => {
                self.opened += 1;
                let id = format!("tab-{}", self.opened);
                self.tabs.push(Page {
                    id: id.clone(),
                    url: "about:blank".into(),
                    title: String::new(),
                });
                json!({ "context": id })
            }
            "browsingContext.close" => {
                self.tabs.retain(|p| p.id != context);
                json!({})
            }
            "browsingContext.navigate" => {
                let url = params["url"].as_str().unwrap_or_default();
                if let Some(page) = self.tabs.iter_mut().find(|p| p.id == context) {
                    page.url = url.into();
                }
                json!({ "navigation": navigation_id(url), "url": url })
            }
            "browsingContext.captureScreenshot" => json!({
                "data": if params["format"]["type"] == "image/jpeg" { JPEG } else { PNG },
            }),
            "script.evaluate" => return self.evaluate(params),
            "script.addPreloadScript" => {
                json!({ "script": format!("preload-{}", self.calls.len()) })
            }
            _ => json!({}),
        })
    }

    fn evaluate(&mut self, params: &Value) -> Result<Value, (&'static str, String)> {
        let expression = params["expression"].as_str().unwrap_or_default();
        let context = params["target"]["context"].as_str().unwrap_or_default();
        let string = |value: &str| {
            Ok(json!({
                "type": "success", "realm": "realm",
                "result": { "type": "string", "value": value },
            }))
        };
        let exception = |text: &str| {
            Ok(json!({
                "type": "exception", "realm": "realm",
                "exceptionDetails": {
                    "text": text, "lineNumber": 0, "columnNumber": 0,
                    "exception": { "type": "error" }, "stackTrace": { "callFrames": [] },
                },
            }))
        };
        if let Some((_, message)) = self
            .throwing
            .iter()
            .find(|(part, _)| expression.contains(part.as_str()))
        {
            return exception(message);
        }
        if let Some(result) = self.answers.get(expression).or_else(|| {
            self.fragment_answers.iter().find_map(|(fragment, value)| {
                expression.contains(fragment.as_str()).then_some(value)
            })
        }) {
            return Ok(json!({ "type": "success", "realm": "realm", "result": result }));
        }
        if context == CHROME {
            // The stream manager: installed, then called by name.
            let Some(call) = expression.strip_prefix("window.__bruhLive.") else {
                self.manager = Some(expression.to_string());
                return string("installed");
            };
            // Only a method the installed script defines answers, as in
            // Firefox: Rust and `webrtc.js` cannot drift apart unnoticed.
            let name = call.split('(').next().unwrap_or_default();
            let defined = self.manager.as_deref().is_some_and(|script| {
                script.lines().any(|line| {
                    let line = line.trim().trim_start_matches("async ");
                    line.starts_with(&format!("{name}(")) && line.ends_with('{')
                })
            });
            if !defined {
                return exception(&format!(
                    "TypeError: window.__bruhLive.{name} is not a function"
                ));
            }
            return string(match name {
                "start" => OFFER,
                "answer" => "answered",
                "show" => "switched",
                "stop" => "stopped",
                _ => "",
            });
        }
        // Which frame has focus, for keys: frames are contexts of their own.
        if expression == crate::live::FOCUSED_FRAME {
            let answer = match self.focus.get(context) {
                Some(Focus::Frame(frame)) => json!({ "type": "array", "value": [
                    { "type": "window", "value": { "context": frame } },
                    { "type": "number", "value": 0 },
                    { "type": "number", "value": 0 },
                    { "type": "string", "value": "focused frame" },
                ] }),
                _ => json!({ "type": "null" }),
            };
            return Ok(json!({ "type": "success", "realm": "realm", "result": answer }));
        }
        // Where focus is, after a click: frames are contexts of their own.
        if expression == crate::live::EDITABLE_FOCUS {
            self.focus_asked.push(context.to_string());
            let focus = match self.focus.get(context) {
                Some(focus) => focus.clone(),
                None if self.tabs.iter().any(|p| p.id == context) => Focus::Editable(false),
                None => Focus::Unreadable,
            };
            let answer =
                |value: Value| Ok(json!({ "type": "success", "realm": "realm", "result": value }));
            return match focus {
                Focus::Editable(editable) => {
                    answer(json!({ "type": "boolean", "value": editable }))
                }
                Focus::Frame(frame) => answer(json!({ "type": "array", "value": [
                    { "type": "window", "value": { "context": frame } },
                    { "type": "number", "value": 0 },
                    { "type": "number", "value": 0 },
                    { "type": "string", "value": "focused frame" },
                ] })),
                Focus::Unreadable => Err(("no such frame", format!("{context} will not say"))),
            };
        }
        let Some(page) = self.tabs.iter().find(|p| p.id == context) else {
            return Err(("no such frame", format!("no context {context}")));
        };
        if expression.contains("location.href") {
            string(&json!([page.url, page.title]).to_string())
        } else if expression == "document.title" {
            string(&page.title)
        } else if expression == "document.readyState" {
            string("complete")
        } else {
            // Everything else the tool asks — focus, settling, what is under a
            // point — reads an empty answer as nothing to report.
            string("")
        }
    }

    /// Whether the newest launch let BiDi script Firefox's chrome: as
    /// Firefox 159 and later decide it, from the environment alone.
    fn system_access(&self) -> bool {
        system_access(&self.dir)
            .last()
            .is_some_and(|granted| *granted)
    }
}

// ----------------------------------------------------- the server half of BiDi

async fn accept(listener: TcpListener, state: Arc<Mutex<State>>) {
    while let Ok((socket, _)) = listener.accept().await {
        tokio::spawn(connection(socket, state.clone()));
    }
}

/// One launch's connection: handshake, then answer until either side leaves.
async fn connection(mut socket: TcpStream, state: Arc<Mutex<State>>) {
    if upgrade(&mut socket).await.is_err() {
        return;
    }
    let (mut read, mut write) = socket.into_split();
    let (outbox, mut queue) = mpsc::unbounded_channel();
    lock(&state).outbox = Some(outbox.clone());
    tokio::spawn(async move {
        while let Some(out) = queue.recv().await {
            match out {
                Out::Text(text) => {
                    if write_frame(&mut write, text.as_bytes()).await.is_err() {
                        return;
                    }
                }
                Out::HangUp => {
                    let _ = write.shutdown().await;
                    return;
                }
            }
        }
    });
    while let Ok(Some(text)) = read_message(&mut read).await {
        let Ok(command) = serde_json::from_str::<Value>(&text) else {
            break;
        };
        let (reply, held) = lock(&state).take(&command);
        match held {
            None => {
                let _ = outbox.send(Out::Text(reply));
            }
            Some(hold) => {
                let outbox = outbox.clone();
                tokio::spawn(async move {
                    hold.arrived.notify_one();
                    hold.release.notified().await;
                    let _ = outbox.send(Out::Text(reply));
                });
            }
        }
    }
}

async fn upgrade(socket: &mut TcpStream) -> std::io::Result<()> {
    let mut request = Vec::new();
    let mut byte = [0u8; 1];
    while !request.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).await?;
        request.push(byte[0]);
    }
    // The client does not verify the accept digest, so none is computed.
    socket
        .write_all(
            b"HTTP/1.1 101 Switching Protocols\r\n\
              Upgrade: websocket\r\n\
              Connection: Upgrade\r\n\
              Sec-WebSocket-Accept: fake\r\n\r\n",
        )
        .await
}

/// One client message, unmasked: a client that forgot to mask is refused, as
/// a server would refuse it.
async fn read_message(socket: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Option<String>> {
    let mut whole = Vec::new();
    loop {
        let mut head = [0u8; 2];
        if socket.read_exact(&mut head).await.is_err() {
            return Ok(None);
        }
        let fin = head[0] & 0x80 != 0;
        let opcode = head[0] & 0x0f;
        if head[1] & 0x80 == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "an unmasked client frame",
            ));
        }
        let len = match head[1] & 0x7f {
            126 => {
                let mut b = [0u8; 2];
                socket.read_exact(&mut b).await?;
                usize::from(u16::from_be_bytes(b))
            }
            127 => {
                let mut b = [0u8; 8];
                socket.read_exact(&mut b).await?;
                u64::from_be_bytes(b) as usize
            }
            n => usize::from(n),
        };
        let mut mask = [0u8; 4];
        socket.read_exact(&mut mask).await?;
        let mut payload = vec![0u8; len];
        socket.read_exact(&mut payload).await?;
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
        match opcode {
            0x8 => return Ok(None),
            0x9 | 0xA => continue,
            _ => whole.extend_from_slice(&payload),
        }
        if fin {
            return Ok(Some(String::from_utf8_lossy(&whole).into_owned()));
        }
    }
}

/// One whole text frame; servers do not mask.
async fn write_frame(
    socket: &mut (impl AsyncWrite + Unpin),
    payload: &[u8],
) -> std::io::Result<()> {
    let mut frame = vec![0x81];
    let n = payload.len();
    if n < 126 {
        frame.push(n as u8);
    } else if let Ok(short) = u16::try_from(n) {
        frame.push(126);
        frame.extend_from_slice(&short.to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(n as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    socket.write_all(&frame).await
}
