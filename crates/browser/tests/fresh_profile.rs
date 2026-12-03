#![cfg(unix)]
//! An explicitly empty browser profile, with no personal Firefox data or network.
//! The offline tests use only FakeFirefox's loopback BiDi server. The ignored
//! real-Firefox test opens a local file and never selects a user's profile.

use bruh_browser::testing::FakeFirefox;
use bruh_browser::{Browser, BrowserCatalog};
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const SAVED_MARKER: &str = "saved-profile-must-not-be-imported";

/// Snapshot contents, permissions and modification times, including the parent
/// directory: even a lock or a discarded sibling snapshot is an unwanted write.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    mode: u32,
    modified: SystemTime,
    bytes: Option<Vec<u8>>,
}

fn tree(root: &Path) -> BTreeMap<PathBuf, Entry> {
    fn visit(root: &Path, path: &Path, entries: &mut BTreeMap<PathBuf, Entry>) {
        let metadata = std::fs::symlink_metadata(path).unwrap();
        assert!(!metadata.file_type().is_symlink());
        entries.insert(
            path.strip_prefix(root).unwrap().to_path_buf(),
            Entry {
                mode: metadata.permissions().mode(),
                modified: metadata.modified().unwrap(),
                bytes: metadata.is_file().then(|| std::fs::read(path).unwrap()),
            },
        );
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                visit(root, &entry.unwrap().path(), entries);
            }
        }
    }
    let mut entries = BTreeMap::new();
    visit(root, root, &mut entries);
    entries
}

fn configured_base(dir: &Path, broken: bool) -> PathBuf {
    let base = dir.join("configured/base");
    std::fs::create_dir_all(&base).unwrap();
    for name in ["prefs.js", "user.js"] {
        std::fs::write(
            base.join(name),
            format!("user_pref(\"test.saved_profile\", \"{SAVED_MARKER}\");\n"),
        )
        .unwrap();
    }
    std::fs::write(
        base.join("bruh-session-cookies.json"),
        serde_json::to_vec(&json!([{
            "domain": "fixture.invalid", "name": "saved_session", "path": "/",
            "value": {"type": "string", "value": SAVED_MARKER},
            "secure": true, "httpOnly": true, "sameSite": "lax"
        }]))
        .unwrap(),
    )
    .unwrap();
    if broken {
        // A selected source that no longer exists must normally fail, not fall
        // back to the static import or repair the selection behind our back.
        std::fs::write(
            base.join(".bruh-source.json"),
            serde_json::to_vec(&json!({
                "version": 1, "source": dir.join("configured/missing-source")
            }))
            .unwrap(),
        )
        .unwrap();
    }
    base
}

struct Fixture {
    dir: tempfile::TempDir,
    fake: FakeFirefox,
    binary: PathBuf,
    base: PathBuf,
}

/// Firefox's stand-in, written once per test binary.
///
/// A child forked while another test writes a script inherits a write handle
/// to it until it execs, and `execve` on a file open for writing fails with
/// `ETXTBSY`. One script, published through a `OnceLock` after its handle is
/// closed, cannot race with itself; each test reaches it through a symlink,
/// which opens nothing for writing.
fn fake_firefox() -> &'static Path {
    const BODY: &str = r#"#!/bin/sh
fixture=$(dirname "$0")
profile=""
previous=""
for arg in "$@"; do
  if [ "$previous" = "--profile" ]; then profile="$arg"; fi
  previous="$arg"
done
[ -d "$profile" ] || exit 9
printf '%s\037' "$@" >> "$fixture/argv"
printf '\n' >> "$fixture/argv"
port=$(cat "$fixture/port")
echo "1761000000000 RemoteAgent WebDriver BiDi listening on ws://127.0.0.1:$port" >&2
exec sleep 300
"#;
    static PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        // Named for its content beside the test binary, as testing::binary()
        // does, so concurrent test binaries share one finished file.
        use std::hash::{Hash, Hasher};
        let mut hasher = std::hash::DefaultHasher::new();
        BODY.hash(&mut hasher);
        let dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);
        let path = dir.join(format!("bruh-fresh-fake-firefox-{:016x}", hasher.finish()));
        if std::fs::read_to_string(&path).ok().as_deref() != Some(BODY) {
            let staging = dir.join(format!(".bruh-fresh-fake-firefox-{}", std::process::id()));
            std::fs::write(&staging, BODY).unwrap();
            std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&staging, &path).unwrap();
        }
        path
    })
}

impl Fixture {
    async fn start(broken: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeFirefox::serve(dir.path()).await;
        let base = configured_base(dir.path(), broken);
        // Unlike testing::binary(), this stand-in cannot infer its fixture from
        // the launch profile: a fresh profile lives in the system temp directory.
        // Each test links the one shared script into its own directory, and the
        // script finds its fixture through that link's `$0`.
        let binary = dir.path().join("firefox");
        std::os::unix::fs::symlink(fake_firefox(), &binary).unwrap();
        Self {
            dir,
            fake,
            binary,
            base,
        }
    }

    fn browser(&self) -> Browser {
        Browser::at(self.binary.clone())
            .with_profile(self.base.clone())
            .with_shots_in(self.dir.path().join("shots"))
            .with_headless(true)
    }

    fn configured(&self) -> PathBuf {
        self.dir.path().join("configured")
    }

    fn profile(&self, launch: usize) -> PathBuf {
        let launches = self.fake.launches();
        let args = &launches[launch];
        let at = args.iter().position(|arg| arg == "--profile").unwrap();
        PathBuf::from(&args[at + 1])
    }

    fn assert_empty_profile(&self, launch: usize) {
        let profile = self.profile(launch);
        assert!(profile.is_dir(), "{} is missing", profile.display());
        assert_eq!(
            std::fs::metadata(&profile).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(profile.starts_with(std::env::temp_dir()));
        assert!(!profile.starts_with(self.dir.path()));
        for name in ["prefs.js", "bruh-session-cookies.json", ".bruh-source.json"] {
            assert!(!profile.join(name).exists(), "imported {name}");
        }
        let prefs = std::fs::read_to_string(profile.join("user.js")).unwrap();
        assert!(!prefs.contains(SAVED_MARKER), "imported saved user.js");
        assert!(!prefs.is_empty(), "launch guardrails were not written");
    }
}

fn eval_args(fresh: Option<bool>, script: &str) -> Value {
    let mut args = json!({"action": "eval", "script": script, "screenshot": false});
    if let Some(fresh) = fresh {
        args["fresh_profile"] = json!(fresh);
    }
    args
}

async fn run(browser: &Browser, args: Value) -> Done {
    match tokio::time::timeout(
        Duration::from_secs(60),
        browser.run(args, &ToolCtx { cwd: ".".into() }),
    )
    .await
    .expect("browser action timed out")
    {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(_) => panic!("browser action unexpectedly deferred"),
    }
}

async fn ok(browser: &Browser, args: Value) -> Done {
    let done = run(browser, args.clone()).await;
    assert!(!done.is_error, "{args} failed: {}", done.text);
    done
}

fn assert_fresh_note(done: &Done, base: &Path) {
    assert!(
        done.text.contains("empty temporary profile"),
        "{}",
        done.text
    );
    assert!(
        !done.text.contains(base.to_str().unwrap()),
        "fresh launch disclosed or claimed to use the configured base: {}",
        done.text
    );
    assert!(done.images.is_empty());
}

#[tokio::test]
async fn explicit_fresh_launch_bypasses_broken_configuration_without_changing_it() {
    let fixture = Fixture::start(true).await;
    let before = tree(&fixture.configured());
    let browser = fixture.browser();
    let first = ok(&browser, eval_args(Some(true), "'local preview'")).await;
    assert_fresh_note(&first, &fixture.base);
    fixture.assert_empty_profile(0);
    assert_eq!(fixture.fake.count("storage.setCookie"), 0);
    assert_eq!(tree(&fixture.configured()), before);

    let second = ok(&browser, eval_args(None, "'still local'")).await;
    assert!(!second.text.contains("empty temporary profile"));
    assert_eq!(fixture.fake.launches().len(), 1);
    ok(&browser, json!({"action": "close"})).await;
    assert_eq!(tree(&fixture.configured()), before);
}

#[tokio::test]
async fn fresh_launch_imports_no_saved_preferences_or_session_cookies() {
    let fixture = Fixture::start(false).await;
    let before = tree(&fixture.configured());
    let browser = fixture.browser();
    ok(&browser, eval_args(Some(true), "'empty'")).await;
    fixture.assert_empty_profile(0);
    assert_eq!(fixture.fake.count("storage.setCookie"), 0);
    assert_eq!(tree(&fixture.configured()), before);
    ok(&browser, json!({"action": "close"})).await;

    // The saved fixture is usable: selecting the normal mode still imports it.
    // This also proves that deliberate close does not retain the fresh choice.
    ok(&browser, eval_args(Some(false), "'saved'")).await;
    let profile = fixture.profile(1);
    assert!(profile.starts_with(fixture.configured()));
    assert!(
        std::fs::read_to_string(profile.join("prefs.js"))
            .unwrap()
            .contains(SAVED_MARKER)
    );
    assert!(
        fixture
            .fake
            .launched_prefs(1)
            .unwrap()
            .contains(SAVED_MARKER)
    );
    assert_eq!(fixture.fake.count("storage.setCookie"), 1);
    ok(&browser, json!({"action": "close"})).await;
}

async fn wait_removed(path: &Path) {
    for _ in 0..200 {
        if !path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!path.exists(), "profile remained at {}", path.display());
}

#[tokio::test]
async fn fresh_profile_is_private_and_removed_on_close_and_drop() {
    let fixture = Fixture::start(true).await;
    let before = tree(&fixture.configured());
    let browser = fixture.browser();
    ok(&browser, eval_args(Some(true), "'close'")).await;
    fixture.assert_empty_profile(0);
    let closed = fixture.profile(0);
    ok(&browser, json!({"action": "close"})).await;
    wait_removed(&closed).await;

    ok(&browser, eval_args(Some(true), "'drop'")).await;
    fixture.assert_empty_profile(1);
    let dropped = fixture.profile(1);
    assert_ne!(closed, dropped);
    drop(browser);
    wait_removed(&dropped).await;
    assert_eq!(tree(&fixture.configured()), before);
}

#[tokio::test]
async fn running_profile_choice_cannot_change_before_an_action_but_can_be_repeated() {
    let fixture = Fixture::start(true).await;
    let browser = fixture.browser();
    ok(&browser, eval_args(Some(true), "'first'")).await;
    let calls = fixture.fake.calls().len();
    let failed = run(&browser, eval_args(Some(false), "'must not execute'")).await;
    assert!(failed.is_error, "{}", failed.text);
    assert!(failed.text.contains("fresh_profile"), "{}", failed.text);
    assert!(failed.text.contains("close"), "{}", failed.text);
    assert_eq!(
        fixture.fake.calls().len(),
        calls,
        "sent BiDi before refusal"
    );
    assert_eq!(fixture.fake.launches().len(), 1);

    ok(&browser, eval_args(Some(true), "'same choice'")).await;
    let active = fixture.fake.tabs()[0].clone();
    assert!(
        fixture
            .fake
            .evaluated_in(&active)
            .contains(&"'same choice'".to_string())
    );
    assert_eq!(fixture.fake.launches().len(), 1);
    ok(&browser, json!({"action": "close"})).await;
}

#[tokio::test]
async fn crash_relaunch_inherits_fresh_choice_when_the_flag_is_omitted() {
    let fixture = Fixture::start(true).await;
    let before = tree(&fixture.configured());
    let browser = Arc::new(fixture.browser());
    // A catalog can observe closure without starting a browser or changing its
    // configuration; avoid a guessed sleep between hang_up and the next action.
    let catalog = BrowserCatalog::new();
    catalog.register("root", &browser);
    let live = catalog.get("root").unwrap();
    ok(&browser, eval_args(Some(true), "'before crash'")).await;
    let old_profile = fixture.profile(0);
    fixture.fake.hang_up();
    tokio::time::timeout(Duration::from_secs(5), async {
        while live.is_running().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("browser did not observe the closed BiDi connection");

    let relaunched = ok(&browser, eval_args(None, "'after crash'")).await;
    assert_fresh_note(&relaunched, &fixture.base);
    assert!(
        relaunched.text.contains("previous browser ended"),
        "{}",
        relaunched.text
    );
    assert_eq!(fixture.fake.launches().len(), 2);
    fixture.assert_empty_profile(1);
    assert_ne!(old_profile, fixture.profile(1));
    wait_removed(&old_profile).await;
    assert_eq!(fixture.fake.count("storage.setCookie"), 0);
    assert_eq!(tree(&fixture.configured()), before);
    ok(&browser, json!({"action": "close"})).await;
}

#[tokio::test]
async fn deliberate_close_resets_to_broken_default_without_silent_fallback() {
    let fixture = Fixture::start(true).await;
    let browser = fixture.browser();
    ok(&browser, eval_args(Some(true), "'fresh'")).await;
    ok(&browser, json!({"action": "close"})).await;

    for fresh in [None, Some(false)] {
        let failed = run(&browser, eval_args(fresh, "'must not execute'")).await;
        assert!(failed.is_error, "{}", failed.text);
        assert!(
            failed.text.contains("selected Firefox profile"),
            "{}",
            failed.text
        );
        assert!(!failed.text.contains("empty temporary profile"));
        assert_eq!(
            fixture.fake.launches().len(),
            1,
            "silently launched a fallback"
        );
    }
    let reopened = ok(&browser, eval_args(Some(true), "'explicitly fresh again'")).await;
    assert_fresh_note(&reopened, &fixture.base);
    assert_eq!(fixture.fake.launches().len(), 2);
    ok(&browser, json!({"action": "close"})).await;
}

#[tokio::test]
async fn fork_starts_with_configured_default_not_the_parents_live_fresh_choice() {
    let fixture = Fixture::start(true).await;
    let parent = fixture.browser();
    ok(&parent, eval_args(Some(true), "'parent'")).await;
    let parent_profile = fixture.profile(0);
    let child = parent.fork();
    let failed = run(&child, eval_args(None, "'must not execute'")).await;
    assert!(failed.is_error, "{}", failed.text);
    assert!(
        failed.text.contains("selected Firefox profile"),
        "{}",
        failed.text
    );
    assert_eq!(fixture.fake.launches().len(), 1);
    assert!(parent_profile.is_dir());

    // The parent's running choice survived the child's failed default launch.
    ok(&parent, eval_args(None, "'parent remains fresh'")).await;
    assert_eq!(fixture.fake.launches().len(), 1);
    ok(&parent, json!({"action": "close"})).await;
}

#[tokio::test]
async fn crash_relaunch_retains_mode_and_notice_across_failed_and_cancelled_relaunches() {
    let fixture = Fixture::start(true).await;
    let browser = Arc::new(fixture.browser());
    let catalog = BrowserCatalog::new();
    catalog.register("root", &browser);
    let live = catalog.get("root").unwrap();

    // Launch headful, ignore_https_errors=true, fresh_profile=true (config default is headless=true).
    ok(
        &browser,
        json!({
            "action": "eval",
            "script": "'initial'",
            "headless": false,
            "ignore_https_errors": true,
            "fresh_profile": true,
        }),
    )
    .await;
    assert!(!fixture.fake.launches()[0].iter().any(|a| a == "--headless"));
    assert_eq!(
        fixture.fake.params_of("session.new")[0]["capabilities"]["acceptInsecureCerts"],
        json!(true)
    );

    // Crash the running browser.
    fixture.fake.hang_up();
    tokio::time::timeout(Duration::from_secs(5), async {
        while live.is_running().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("browser did not observe the closed BiDi connection");

    // 1. A failed relaunch must NOT forget Died.
    fixture.fake.fail("session.new", true);
    let failed = run(&browser, eval_args(None, "'relaunch-fails'")).await;
    assert!(failed.is_error, "{}", failed.text);
    fixture.fake.fail("session.new", false);

    // 2. A cancelled (dropped) relaunch must NOT forget Died either.
    let held = fixture.fake.hold("session.new");
    let b = Arc::clone(&browser);
    let cancelled = tokio::spawn(async move { run(&b, eval_args(None, "'cancelled'")).await });
    held.arrived().await;
    cancelled.abort();
    assert!(cancelled.await.unwrap_err().is_cancelled());
    drop(held);

    // 3. The next call omits all mode flags and must still inherit headful,
    //    ignore_https_errors=true, fresh_profile=true, and the crash notice.
    let relaunched = ok(&browser, eval_args(None, "'recovered'")).await;
    assert_fresh_note(&relaunched, &fixture.base);
    assert!(
        relaunched.text.contains("previous browser ended"),
        "{}",
        relaunched.text
    );
    assert!(
        relaunched.text.contains("headful"),
        "expected headful notice: {}",
        relaunched.text
    );
    let launches = fixture.fake.launches();
    let last_launch = launches.last().unwrap();
    assert!(
        !last_launch.iter().any(|a| a == "--headless"),
        "relaunch silently fell back to headless: {last_launch:?}"
    );
    let session_news = fixture.fake.params_of("session.new");
    assert_eq!(
        session_news.last().unwrap()["capabilities"]["acceptInsecureCerts"],
        json!(true)
    );

    // 4. Crash again, fail a relaunch, then deliberate `close` clears the pending Died.
    fixture.fake.hang_up();
    tokio::time::timeout(Duration::from_secs(5), async {
        while live.is_running().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("browser did not observe second close");
    fixture.fake.fail("session.new", true);
    assert!(run(&browser, eval_args(None, "'fails'")).await.is_error);
    fixture.fake.fail("session.new", false);
    ok(&browser, json!({"action": "close"})).await;

    // Now the default broken configured profile applies again (not fresh_profile=true).
    let after_close = run(&browser, eval_args(None, "'must fail on broken base'")).await;
    assert!(after_close.is_error, "{}", after_close.text);
    assert!(
        after_close.text.contains("selected Firefox profile"),
        "{}",
        after_close.text
    );
}

#[tokio::test]
#[ignore = "needs real Firefox; uses only a local file and synthetic broken profile"]
async fn real_firefox_opens_local_file_with_fresh_profile_despite_broken_base() {
    let dir = tempfile::tempdir().unwrap();
    let base = configured_base(dir.path(), true);
    let configured = dir.path().join("configured");
    let before = tree(&configured);
    let page = dir.path().join("preview.html");
    std::fs::write(
        &page,
        "<!doctype html><title>Fresh local preview</title><body>fresh-local-marker</body>",
    )
    .unwrap();
    let browser = Browser::detect()
        .expect("no Firefox found; set BRUH_FIREFOX")
        .with_profile(base.clone())
        .with_shots_in(dir.path().join("shots"))
        .with_headless(true);
    let opened = ok(
        &browser,
        json!({
            "action": "navigate", "url": format!("file://{}", page.display()),
            "fresh_profile": true, "screenshot": false
        }),
    )
    .await;
    assert_fresh_note(&opened, &base);
    let body = ok(&browser, eval_args(None, "document.body.textContent")).await;
    assert!(
        body.text.contains("result: fresh-local-marker"),
        "{}",
        body.text
    );
    assert_eq!(tree(&configured), before);
    ok(&browser, json!({"action": "close"})).await;
    assert_eq!(tree(&configured), before);

    let failed = run(&browser, eval_args(None, "'must not execute'")).await;
    assert!(failed.is_error, "{}", failed.text);
    assert!(
        failed.text.contains("selected Firefox profile"),
        "{}",
        failed.text
    );
}
