#![cfg(unix)]
//! The live viewer (RFC 0026) against a Firefox that is not one
//! (`bruh_browser::testing`): who may script Firefox's chrome, takeover and
//! refusal, the page recorder's trace, streams, viewer input and the catalog's
//! change notices — everything that needs a launched browser, with nothing
//! installed and nothing off this machine.
//!
//! What the fake cannot prove is that Firefox agrees with these shapes; that
//! is `tests/live_firefox.rs`, which needs a real one.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use bruh_browser::live::{Activity, Input, Pointer};
use bruh_browser::testing::{CHROME, FakeFirefox, Focus, OFFER, URL_MAX, VALUE_MAX};
use bruh_browser::{Browser, BrowserCatalog, LiveBrowser};
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};

// ---------------------------------------------------------------- helpers

/// A browser as `bruh web` registers one: watchable (it has a catalog),
/// under the root's name.
struct Watched {
    fake: FakeFirefox,
    catalog: BrowserCatalog,
    browser: Arc<Browser>,
    live: LiveBrowser,
}

async fn watched() -> Watched {
    let fake = FakeFirefox::start().await;
    fake.set_page("tab-1", "https://shop.test/cart", "Cart");
    let catalog = BrowserCatalog::new();
    let browser = Arc::new(fake.browser().with_catalog(catalog.clone()));
    catalog.register("root", &browser);
    let live = catalog.get("root").expect("just registered");
    Watched {
        fake,
        catalog,
        browser,
        live,
    }
}

fn ctx() -> ToolCtx {
    ToolCtx {
        cwd: std::path::PathBuf::from("."),
    }
}

async fn run(b: &Browser, args: Value) -> Done {
    match b.run(args, &ctx()).await {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("a browser action deferred, and none may"),
    }
}

async fn ok(b: &Browser, args: Value) -> Done {
    let done = run(b, args.clone()).await;
    assert!(!done.is_error, "{args} failed:\n{}", done.text);
    done
}

fn refused(done: &Done) -> bool {
    done.is_error && done.text.contains("taken control")
}

/// Poll until `probe` holds. Events reach the observer off the connection,
/// after the push that sent them returned.
async fn eventually(what: &str, mut probe: impl AsyncFnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !probe().await {
        assert!(tokio::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Wait for the trace to hold exactly `n` steps.
async fn recorded(live: &LiveBrowser, n: usize) {
    eventually(&format!("{n} recorded steps"), async || {
        let have = live.status().await.recorded_steps;
        assert!(have <= n, "{have} steps recorded, expected {n}");
        have == n
    })
    .await;
}

/// Wait until the observer has seen everything pushed so far. Only for when
/// nothing else bumps the catalog — reports while nothing is recorded, or in
/// private mode — since the bump awaited is a new tab's, pushed last.
async fn observed(w: &Watched) {
    let mut changes = w.catalog.changes();
    changes.mark_unchanged();
    w.fake.context_created("tab-barrier", None, "about:blank");
    tokio::time::timeout(Duration::from_secs(5), changes.changed())
        .await
        .expect("the observer never saw the new tab")
        .unwrap();
}

fn kinds(activity: &Activity) -> Vec<&str> {
    activity.steps.iter().map(|s| s.kind.as_str()).collect()
}

fn summaries(activity: &Activity) -> Vec<&str> {
    activity.steps.iter().map(|s| s.summary.as_str()).collect()
}

/// A recorder report of a click on `target` in the top frame at `url`. The
/// page says where it is with every report, and a new address is a step.
fn click_on(url: &str, target: &str) -> Value {
    json!({ "kind": "click", "top": true, "url": url, "target": target })
}

/// The same, on the page every watchable fake starts at.
fn click(target: &str) -> Value {
    click_on("https://shop.test/cart", target)
}

/// A JavaScript string literal, as the stream manager is called with.
fn js(value: &str) -> String {
    serde_json::to_string(value).unwrap()
}

/// Calls on the stream manager in Firefox's chrome, without its installation.
fn manager_calls(fake: &FakeFirefox) -> Vec<String> {
    fake.evaluated_in(CHROME)
        .into_iter()
        .filter(|e| e.starts_with("window.__bruhLive."))
        .collect()
}

/// The activity once its last step says `summary`. Events reach the observer
/// in order, so once the step a test pushed last is in, everything pushed
/// before it was seen; only a count is public, so look, and put back.
async fn activity_through(w: &Watched, summary: &str) -> Activity {
    let mut found = None;
    eventually(&format!("{summary:?} recorded"), async || {
        let Some(taken) = w.catalog.take_activity("root").await else {
            return false;
        };
        if taken.steps.last().is_some_and(|s| s.summary == summary) {
            found = Some(taken);
            return true;
        }
        w.catalog.restore_activity(taken);
        false
    })
    .await;
    found.unwrap()
}

fn subscribed(fake: &FakeFirefox) -> Vec<String> {
    fake.params_of("session.subscribe")
        .iter()
        .flat_map(|p| p["events"].as_array().cloned().unwrap_or_default())
        .filter_map(|e| e.as_str().map(String::from))
        .collect()
}

// ---------------------------------------------------------------- launch

/// Chrome scripting over loopback BiDi is everything the user can do, so only
/// a browser a frontend shows — and streams natively — is launched with it.
#[tokio::test]
async fn only_a_watchable_browser_lets_bidi_script_firefoxs_chrome() {
    let fake = FakeFirefox::start().await;
    let has = |launch: &[String], flag: &str| launch.iter().any(|a| a == flag);

    let plain = fake.browser();
    ok(&plain, json!({ "action": "screenshot" })).await;
    let launch = &fake.launches()[0];
    assert!(has(launch, "--headless"), "{launch:?}");
    // Its pages keep Firefox's back-forward cache.
    let prefs = fake.launched_prefs(0).expect("the profile's user.js");
    assert!(!prefs.contains("max_total_viewers"), "{prefs}");
    assert!(
        !has(launch, "--remote-allow-system-access"),
        "a browser without a catalog opened its chrome to BiDi: {launch:?}"
    );
    assert_eq!(
        fake.system_access_launches(),
        [false],
        "a browser without a catalog opened its chrome to BiDi"
    );
    // Nor is anything of the viewer's installed in it.
    assert!(fake.recorder_channel().is_none());
    assert!(!subscribed(&fake).iter().any(|e| e == "script.message"));
    assert!(
        fake.params_of("browsingContext.getTree")
            .iter()
            .all(|p| p["moz:scope"].is_null())
    );
    ok(&plain, json!({ "action": "close" })).await;

    let catalog = BrowserCatalog::new();
    let shown = Arc::new(fake.browser().with_catalog(catalog.clone()));
    catalog.register("root", &shown);
    ok(&shown, json!({ "action": "screenshot" })).await;
    let launches = fake.launches();
    assert_eq!(launches.len(), 2, "{launches:?}");
    assert!(has(&launches[1], "--headless"), "{:?}", launches[1]);
    // Firefox 159 reads system access from the environment only, and the old
    // flag makes its initial tab unusable.
    assert!(
        !has(&launches[1], "--remote-allow-system-access"),
        "{:?}",
        launches[1]
    );
    assert_eq!(
        fake.system_access_launches(),
        [false, true],
        "a watchable browser cannot stream natively"
    );
    // A restored page announces no load and its recorder falls silent.
    let prefs = fake.launched_prefs(1).expect("the profile's user.js");
    assert!(
        prefs.contains("user_pref(\"browser.sessionhistory.max_total_viewers\", 0);"),
        "{prefs}"
    );
    assert!(catalog.get("root").unwrap().status().await.webrtc);
}

// --------------------------------------------------------------- control

#[tokio::test]
async fn a_human_in_control_refuses_the_agent_without_a_word_to_firefox() {
    let w = watched().await;
    ok(&w.browser, json!({ "action": "screenshot" })).await;
    w.live.take_control().await.unwrap();

    let sent = w.fake.calls().len();
    for args in [
        json!({ "action": "screenshot" }),
        json!({ "action": "click", "x": 5, "y": 5 }),
        json!({ "action": "navigate", "url": "https://elsewhere.test" }),
        // Nor may the agent close the browser out from under the human.
        json!({ "action": "close" }),
    ] {
        let done = run(&w.browser, args.clone()).await;
        assert!(
            refused(&done),
            "{args} while the human drives: {}",
            done.text
        );
    }
    assert_eq!(
        w.fake.calls().len(),
        sent,
        "a refused action still reached Firefox: {:?}",
        &w.fake.methods()[sent..]
    );
    assert!(w.live.is_running().await);

    w.live.release_control().await.unwrap();
    ok(&w.browser, json!({ "action": "screenshot" })).await;
}

/// Taking control waits for the agent's action in flight rather than cutting
/// it off, and nothing new starts meanwhile — not even an action that was
/// already waiting its turn when control was taken.
#[tokio::test]
async fn an_action_in_flight_finishes_and_the_next_is_refused() {
    let w = watched().await;
    ok(&w.browser, json!({ "action": "screenshot" })).await;

    let held = w.fake.hold("browsingContext.captureScreenshot");
    let browser = w.browser.clone();
    let action =
        tokio::spawn(async move { run(&browser, json!({ "action": "screenshot" })).await });
    held.arrived().await;
    let browser = w.browser.clone();
    let queued =
        tokio::spawn(async move { run(&browser, json!({ "action": "screenshot" })).await });
    // A single-threaded runtime: a few turns park it behind the one in flight.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let live = w.live.clone();
    let taking = tokio::spawn(async move { live.take_control().await });
    eventually("the human holds control", async || {
        w.live.status().await.human
    })
    .await;
    assert!(
        !taking.is_finished(),
        "taking control did not wait for the action in flight"
    );
    // The page is still the agent's: what it reports now is not the human's.
    w.fake.report("tab-1", click("button \"Agent's\""));
    w.fake.console("tab-1", "error", "the agent's error");
    observed(&w).await;
    assert_eq!(w.live.status().await.recorded_steps, 0);

    held.release();
    let done = action.await.unwrap();
    assert!(
        !done.is_error,
        "the action in flight was cut off: {}",
        done.text
    );
    assert_eq!(done.images.len(), 1);
    let queued = queued.await.unwrap();
    assert!(refused(&queued), "{}", queued.text);
    taking.await.unwrap().unwrap();
    assert_eq!(w.fake.count("browsingContext.captureScreenshot"), 2);

    let next = run(&w.browser, json!({ "action": "screenshot" })).await;
    assert!(refused(&next), "{}", next.text);
    // Recording began once the agent's action was over: the page is the human's.
    w.fake.report("tab-1", click("button \"Pay\""));
    recorded(&w.live, 1).await;
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(summaries(&activity), ["Clicked button \"Pay\""]);
}

/// An agent action that outlasts the wait goes on, and nothing it causes is
/// the human's: recording starts when it ends, not when the wait gave up.
#[tokio::test]
async fn an_action_outlasting_the_wait_is_not_recorded_as_the_humans() {
    let w = watched().await;
    ok(&w.browser, json!({ "action": "screenshot" })).await;
    let held = w.fake.hold("browsingContext.captureScreenshot");
    let browser = w.browser.clone();
    let action =
        tokio::spawn(async move { run(&browser, json!({ "action": "screenshot" })).await });
    held.arrived().await;

    let started = tokio::time::Instant::now();
    w.live.take_control().await.unwrap();
    // It gave up waiting (five seconds), and the human has control.
    assert!(started.elapsed() >= Duration::from_secs(4));
    assert!(w.live.status().await.human);
    assert!(!action.is_finished());
    w.fake.report("tab-1", click("button \"Agent's\""));
    observed(&w).await;
    assert_eq!(w.live.status().await.recorded_steps, 0);

    held.release();
    assert!(!action.await.unwrap().is_error);
    w.fake.report("tab-1", click("button \"Human's\""));
    recorded(&w.live, 1).await;
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(summaries(&activity), ["Clicked button \"Human's\""]);
}

/// A caller that goes away mid-takeover — a reload, a dropped connection —
/// leaves the human in control, and recorded once the agent's action ends.
#[tokio::test]
async fn a_takeover_whose_caller_went_away_still_records() {
    let w = watched().await;
    ok(&w.browser, json!({ "action": "screenshot" })).await;
    let held = w.fake.hold("browsingContext.captureScreenshot");
    let browser = w.browser.clone();
    let action =
        tokio::spawn(async move { run(&browser, json!({ "action": "screenshot" })).await });
    held.arrived().await;

    assert!(
        tokio::time::timeout(Duration::from_millis(200), w.live.take_control())
            .await
            .is_err(),
        "took control past an action in flight"
    );
    assert!(w.live.status().await.human);
    w.fake.report("tab-1", click("button \"Agent's\""));
    observed(&w).await;
    assert_eq!(w.live.status().await.recorded_steps, 0);

    held.release();
    assert!(!action.await.unwrap().is_error);
    w.fake.report("tab-1", click("button \"Human's\""));
    recorded(&w.live, 1).await;
    // Taking control again is taking what is already held.
    w.live.take_control().await.unwrap();
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(summaries(&activity), ["Clicked button \"Human's\""]);
    assert!(activity.held && activity.taken);
}

/// A page that will not answer holds up neither a takeover nor the human's
/// message: where it is, asked last, is given up on after a moment. And a
/// message abandoned while it asks loses none of the steps.
#[tokio::test]
async fn a_page_that_will_not_answer_holds_up_nothing() {
    let w = watched().await;
    w.live.open().await.unwrap();
    // Two seconds for the page, with room to spare.
    let bound = Duration::from_secs(4);

    let held = w.fake.hold("script.evaluate");
    let started = tokio::time::Instant::now();
    w.live.take_control().await.unwrap();
    assert!(started.elapsed() < bound, "{:?}", started.elapsed());
    held.release();
    w.fake.report("tab-1", click("button \"Pay\""));
    recorded(&w.live, 1).await;

    let held = w.fake.hold("script.evaluate");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), w.catalog.take_activity("root"))
            .await
            .is_err()
    );
    held.arrived().await;
    assert_eq!(w.live.status().await.recorded_steps, 1, "steps were lost");
    held.release();

    let held = w.fake.hold("script.evaluate");
    let started = tokio::time::Instant::now();
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert!(started.elapsed() < bound, "{:?}", started.elapsed());
    assert_eq!(summaries(&activity), ["Clicked button \"Pay\""]);
    assert_eq!(activity.url, "", "where the page is was not known");
    held.release();
}

/// Steps a takeover recorded, handed over after control came back and then
/// put back because their message was refused, are still a takeover's.
#[tokio::test]
async fn a_takeover_handed_back_and_put_back_is_still_a_takeover() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.fake.report("tab-1", click("button \"Pay\""));
    recorded(&w.live, 1).await;
    w.live.release_control().await.unwrap();

    let first = w.catalog.take_activity("root").await.unwrap();
    assert!(first.taken && !first.held, "{first:?}");
    w.catalog.restore_activity(first);
    let again = w.catalog.take_activity("root").await.unwrap();
    assert!(again.taken && !again.held, "{again:?}");
    let block = again.prompt_block();
    assert!(
        block.contains("took control of your browser and did the above. They have handed it back"),
        "{block}"
    );
}

/// A takeover that could not start Firefox took nothing over: marks made
/// later, while the agent drives, are described as marks.
#[tokio::test]
async fn marks_after_a_takeover_that_never_started_are_marks() {
    let w = watched().await;
    w.fake.fail("session.new", true);
    assert!(w.live.take_control().await.is_err());
    let status = w.live.status().await;
    assert!(!status.human && !status.running, "{status:?}");
    w.fake.fail("session.new", false);

    ok(&w.browser, json!({ "action": "screenshot" })).await;
    w.live.mark("this one", None).await.unwrap();
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&activity), ["mark"]);
    assert!(!activity.taken && !activity.held, "{activity:?}");
    let block = activity.prompt_block();
    assert!(
        block.contains("marked the above moments while you drove it"),
        "{block}"
    );
}

/// A takeover handed back without a step recorded hands nothing back: marks
/// made later, while the agent drives, are described as marks.
#[tokio::test]
async fn marks_after_a_takeover_that_recorded_nothing_are_marks() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.live.release_control().await.unwrap();
    assert!(w.catalog.take_activity("root").await.is_none());

    w.live.mark("this one", None).await.unwrap();
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&activity), ["mark"]);
    assert!(!activity.taken && !activity.held, "{activity:?}");
    let block = activity.prompt_block();
    assert!(
        block.contains("marked the above moments while you drove it"),
        "{block}"
    );
}

/// A takeover that fails leaves what was already waiting as it was: marks
/// stay marks, and a takeover's steps put back stay a takeover's.
#[tokio::test]
async fn a_failed_takeover_leaves_what_waits_as_it_was() {
    let w = watched().await;
    let fail_to_take = async || {
        ok(&w.browser, json!({ "action": "close" })).await;
        w.fake.fail("session.new", true);
        assert!(w.live.take_control().await.is_err());
        w.fake.fail("session.new", false);
        assert!(!w.live.status().await.human);
    };

    ok(&w.browser, json!({ "action": "screenshot" })).await;
    w.live.mark("while it drove", None).await.unwrap();
    fail_to_take().await;
    let marks = w.catalog.take_activity("root").await.unwrap();
    assert!(!marks.taken, "{marks:?}");
    assert!(
        marks
            .prompt_block()
            .contains("marked the above moments while you drove it")
    );

    w.live.take_control().await.unwrap();
    w.fake.report("tab-1", click("button \"Pay\""));
    recorded(&w.live, 1).await;
    w.live.release_control().await.unwrap();
    let first = w.catalog.take_activity("root").await.unwrap();
    w.catalog.restore_activity(first);
    fail_to_take().await;
    let again = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(summaries(&again), ["Clicked button \"Pay\""]);
    assert!(again.taken, "{again:?}");
    assert!(
        again
            .prompt_block()
            .contains("took control of your browser and did the above. They have handed it back")
    );
}

/// A takeover that records nothing, whether it is handed back or never
/// starts, leaves no clock behind: a later mark is timed from itself.
#[tokio::test]
async fn a_takeover_that_recorded_nothing_leaves_no_clock_behind() {
    let w = watched().await;
    let idle = Duration::from_millis(400);

    w.live.take_control().await.unwrap();
    tokio::time::sleep(idle).await;
    w.live.release_control().await.unwrap();
    w.live.mark("after a handback", None).await.unwrap();
    let marked = w.catalog.take_activity("root").await.unwrap();
    assert!(marked.steps[0].t < 200, "{:?}", marked.steps);

    ok(&w.browser, json!({ "action": "close" })).await;
    w.fake.fail("session.new", true);
    let held = w.fake.hold("session.new");
    let live = w.live.clone();
    let taking = tokio::spawn(async move { live.take_control().await });
    held.arrived().await;
    tokio::time::sleep(idle).await;
    held.release();
    assert!(taking.await.unwrap().is_err());
    w.fake.fail("session.new", false);
    ok(&w.browser, json!({ "action": "screenshot" })).await;
    w.live.mark("after a failed takeover", None).await.unwrap();
    let marked = w.catalog.take_activity("root").await.unwrap();
    assert!(marked.steps[0].t < 200, "{:?}", marked.steps);
}

/// A launch holds the session for seconds; the human's message does not wait
/// for it. The steps go without where the page is.
#[tokio::test]
async fn steps_are_handed_over_while_a_launch_holds_the_session() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.fake.report("tab-1", click("button \"Pay\""));
    recorded(&w.live, 1).await;
    w.live.release_control().await.unwrap();
    ok(&w.browser, json!({ "action": "close" })).await;

    let held = w.fake.hold("session.new");
    let browser = w.browser.clone();
    let relaunch =
        tokio::spawn(async move { run(&browser, json!({ "action": "screenshot" })).await });
    held.arrived().await;
    let started = tokio::time::Instant::now();
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(summaries(&activity), ["Clicked button \"Pay\""]);
    assert_eq!(activity.url, "");
    held.release();
    assert!(!relaunch.await.unwrap().is_error);
}

/// A page's address and title go into the handback bounded, like everything
/// else a page says: a SAML redirect or a hostile title cannot push the
/// human's steps out of it, or make it enormous.
#[tokio::test]
async fn a_pages_enormous_address_and_title_are_clipped_and_the_steps_survive() {
    let w = watched().await;
    let url = format!("https://sso.test/saml?r={}", "a".repeat(60 * 1024));
    w.fake.set_page("tab-1", &url, &"t".repeat(100 * 1024));
    w.live.take_control().await.unwrap();
    for n in 0..5 {
        w.fake
            .report("tab-1", click_on(&url, &format!("button \"{n}\"")));
    }
    recorded(&w.live, 5).await;
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&activity), ["click"; 5]);
    assert!(activity.url.starts_with("https://sso.test/saml?r=aaa"));
    assert!(activity.url.chars().count() <= URL_MAX);
    assert!(activity.title.chars().count() <= VALUE_MAX);
    let block = activity.prompt_block();
    assert!(block.len() < 16 * 1024, "{} bytes", block.len());
    for n in 0..5 {
        assert!(
            block.contains(&format!("Clicked button \\\"{n}\\\"")),
            "{n}"
        );
    }
}

/// Input that waited behind a handback would land on the agent's page; it is
/// refused instead, and never reaches Firefox.
#[tokio::test]
async fn input_queued_behind_a_handback_is_refused() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let to = |x: f64| {
        vec![Input::Pointer {
            kind: Pointer::Move,
            x,
            y: x,
            button: 0,
        }]
    };
    let held = w.fake.hold("input.performActions");
    let live = w.live.clone();
    let first = tokio::spawn(async move { live.input(None, to(1.0)).await });
    held.arrived().await;
    let live = w.live.clone();
    let releasing = tokio::spawn(async move { live.release_control().await });
    // A single-threaded runtime: a few turns queue each behind the one before.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let live = w.live.clone();
    let late = tokio::spawn(async move { live.input(None, to(2.0)).await });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!late.is_finished(), "refused before it waited");

    held.release();
    first.await.unwrap().unwrap();
    releasing.await.unwrap().unwrap();
    let error = late.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("take control"), "{error:#}");
    assert_eq!(w.fake.count("input.performActions"), 1);
}

/// A tab closed in Firefox itself, not through the viewer, leaves the list.
#[tokio::test]
async fn a_tab_firefox_closes_on_its_own_leaves_the_status() {
    let w = watched().await;
    w.fake.open_tab("https://b.test/", "B");
    w.live.open().await.unwrap();
    assert_eq!(w.live.status().await.tabs.len(), 2);
    let mut changes = w.catalog.changes();
    changes.mark_unchanged();
    w.fake.close_tab("tab-2");
    tokio::time::timeout(Duration::from_secs(5), changes.changed())
        .await
        .expect("a closed tab went unannounced")
        .unwrap();
    let tabs: Vec<String> = w
        .live
        .status()
        .await
        .tabs
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(tabs, ["tab-1"]);
}

/// What the agent was last shown is not what the page is after a human drove
/// it: the next implied screenshot is sent, not described as unchanged.
#[tokio::test]
async fn handing_back_makes_the_agent_look_afresh() {
    let w = watched().await;
    let first = ok(&w.browser, json!({ "action": "click", "x": 1, "y": 1 })).await;
    assert_eq!(first.images.len(), 1);
    let same = ok(&w.browser, json!({ "action": "click", "x": 2, "y": 2 })).await;
    assert!(
        same.images.is_empty() && same.text.contains("unchanged"),
        "{}",
        same.text
    );

    w.live.take_control().await.unwrap();
    w.live.set_private(true).unwrap();
    let before = w.fake.count("input.releaseActions");
    w.live.release_control().await.unwrap();
    // Whatever the human held down is let go.
    assert_eq!(w.fake.count("input.releaseActions"), before + 1);
    assert_eq!(
        w.fake.params_of("input.releaseActions").last().unwrap()["context"],
        "tab-1"
    );
    let status = w.live.status().await;
    assert!(!status.human && !status.private_mode, "{status:?}");

    let after = ok(&w.browser, json!({ "action": "click", "x": 3, "y": 3 })).await;
    assert_eq!(after.images.len(), 1, "{}", after.text);
    assert!(!after.text.contains("unchanged"), "{}", after.text);

    // Private mode ended with control, and says so in the trace.
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&activity), ["private"]);
    assert!(!activity.held && activity.taken);
}

/// Steps handed over say whether control is still held; steps whose message
/// was refused go back ahead of any recorded since.
#[tokio::test]
async fn handed_over_steps_say_who_holds_control_and_go_back_if_refused() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.fake.report("tab-1", click("button \"A\""));
    recorded(&w.live, 1).await;

    let held = w.catalog.take_activity("root").await.unwrap();
    assert!(held.held && held.taken);
    assert_eq!(summaries(&held), ["Clicked button \"A\""]);
    assert_eq!(
        (
            held.url.as_str(),
            held.title.as_str(),
            held.viewport.as_str()
        ),
        ("https://shop.test/cart", "Cart", "1280x800")
    );
    assert_eq!(w.live.status().await.recorded_steps, 0);

    // Still recording: the human has not handed back.
    w.fake.report("tab-1", click("button \"B\""));
    recorded(&w.live, 1).await;
    w.live.release_control().await.unwrap();

    w.catalog.restore_activity(held);
    assert_eq!(w.live.status().await.recorded_steps, 2);
    let back = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(
        summaries(&back),
        ["Clicked button \"A\"", "Clicked button \"B\""]
    );
    assert!(!back.held && back.taken);
    assert!(w.catalog.take_activity("root").await.is_none());
}

#[tokio::test]
async fn private_mode_drops_what_happens_in_it_and_leaves_a_gap() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.fake.report("tab-1", click("button \"Before\""));
    recorded(&w.live, 1).await;

    w.live.set_private(true).unwrap();
    assert!(w.live.status().await.private_mode);
    w.fake.report(
        "tab-1",
        json!({ "kind": "input", "top": true, "target": "textbox \"Card\"", "value": "4111" }),
    );
    w.fake.console("tab-1", "error", "card rejected");
    observed(&w).await;
    assert_eq!(w.live.status().await.recorded_steps, 1);

    w.live.set_private(false).unwrap();
    assert!(!w.live.status().await.private_mode);
    w.fake.report("tab-1", click("button \"After\""));
    recorded(&w.live, 3).await;

    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&activity), ["click", "private", "click"]);
    assert_eq!(
        activity.steps[1].summary,
        "Private mode was on: 2 step(s) were not recorded"
    );
    assert_eq!(activity.steps[1].details["unrecorded"], 2);
    assert!(!summaries(&activity).concat().contains("4111"));
}

#[tokio::test]
async fn discarding_empties_the_trace_but_not_what_is_known_of_the_tabs() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.fake.load("tab-1", "https://shop.test/b");
    w.fake
        .report("tab-1", click_on("https://shop.test/b", "button \"Pay\""));
    recorded(&w.live, 2).await;

    w.live.discard_activity();
    assert_eq!(w.live.status().await.recorded_steps, 0);
    assert!(w.catalog.take_activity("root").await.is_none());

    // The tab is still known to be at b, so b confirmed again is not a step;
    // and the human, still in control, is still recorded.
    w.fake.load("tab-1", "https://shop.test/b");
    w.fake
        .report("tab-1", click_on("https://shop.test/b", "button \"Again\""));
    recorded(&w.live, 1).await;
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(summaries(&activity), ["Clicked button \"Again\""]);
    assert!(activity.held && activity.taken);
}

// -------------------------------------------------------------- recorder

#[tokio::test]
async fn the_page_recorder_is_installed_sandboxed_and_heard_only_from_the_human() {
    let w = watched().await;
    w.live.open().await.unwrap();

    let events = subscribed(&w.fake);
    for event in [
        "script.message",
        "browsingContext.navigationCommitted",
        "browsingContext.load",
        "browsingContext.fragmentNavigated",
        "browsingContext.historyUpdated",
        "browsingContext.navigationFailed",
    ] {
        assert!(events.iter().any(|e| e == event), "{event}: {events:?}");
    }
    let recorder = w
        .fake
        .params_of("script.addPreloadScript")
        .into_iter()
        .find(|p| p.get("sandbox").is_some())
        .expect("no sandboxed preload script");
    // Its own sandbox: the page can neither see it nor forge its reports.
    assert_eq!(recorder["sandbox"], "bruh-recorder");
    assert_eq!(
        recorder["arguments"],
        json!([{ "type": "channel", "value": { "channel": "bruh-recorder" } }])
    );
    let function = recorder["functionDeclaration"].as_str().unwrap();
    assert!(
        !function.contains("__SENSITIVE__"),
        "the sensitive-field helper was never substituted"
    );
    assert!(function.contains("const sensitiveField"), "{function}");

    // Before anyone takes control, what the page does is the agent's.
    w.fake.report("tab-1", click("button \"Early\""));
    w.fake.console("tab-1", "error", "early error");
    w.fake.fetch_error(
        "tab-1",
        "GET",
        "https://api.shop.test/early",
        "NS_ERROR_FAILURE",
    );
    w.fake.prompt("tab-1", "alert", "early dialog");
    observed(&w).await;
    assert_eq!(w.live.status().await.recorded_steps, 0);

    w.live.take_control().await.unwrap();
    // A frame is not a tab, and its loads are not the human navigating.
    w.fake
        .context_created("frame-1", Some("tab-1"), "about:blank");
    w.fake.load("frame-1", "https://ads.test/banner");
    w.fake.report(
        "tab-1",
        json!({
            "kind": "click", "top": true, "url": "https://shop.test/cart",
            "target": "button \"Apply coupon\"", "selector": "#apply", "x": 200, "y": 130,
        }),
    );
    // Only the recorder's channel is heard.
    w.fake.message(
        "somebody-else",
        "tab-1",
        &click("button \"Forged\"").to_string(),
    );
    w.fake.report(
        "tab-1",
        json!({
            "kind": "input", "top": true, "url": "https://shop.test/cart",
            "target": "textbox \"Promo code\"", "selector": "#code", "value": "SAVE20",
        }),
    );
    w.fake.console("tab-1", "info", "just chatter");
    w.fake
        .console("tab-1", "error", "TypeError: coupon is undefined");
    w.fake.fetch_error(
        "tab-1",
        "POST",
        "https://api.shop.test/coupon",
        "NS_ERROR_CONNECTION_REFUSED",
    );
    w.fake.prompt("tab-1", "alert", "Coupon applied");
    w.fake
        .set_page("tab-1", "https://shop.test/checkout", "Checkout");
    w.fake.load("tab-1", "https://shop.test/checkout");
    recorded(&w.live, 6).await;

    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(
        summaries(&activity),
        [
            "Clicked button \"Apply coupon\"",
            "Typed \"SAVE20\" into textbox \"Promo code\"",
            "Console error: TypeError: coupon is undefined",
            "Request failed: POST https://api.shop.test/coupon (NS_ERROR_CONNECTION_REFUSED)",
            "The page showed a alert: \"Coupon applied\" (accepted)",
            "Page navigated to https://shop.test/checkout",
        ]
    );
    assert_eq!(
        kinds(&activity),
        [
            "click",
            "input",
            "console",
            "network",
            "dialog",
            "navigation"
        ]
    );
    let clicked = &activity.steps[0].details;
    assert_eq!(
        (&clicked["selector"], &clicked["x"], &clicked["y"]),
        (&json!("#apply"), &json!(200), &json!(130))
    );
    assert_eq!(activity.steps[1].details["value"], "SAVE20");
    assert_eq!(
        (activity.url.as_str(), activity.title.as_str()),
        ("https://shop.test/checkout", "Checkout")
    );
    assert!(activity.held && activity.taken);
}

// --------------------------------------------------------------- streams

#[tokio::test]
async fn streams_are_bounded_known_by_id_and_forgotten_with_their_firefox() {
    let w = watched().await;
    w.live.open().await.unwrap();

    let mut ids = Vec::new();
    // One more than a browser keeps: a viewer that reconnects without stopping.
    for _ in 0..5 {
        let (id, offer) = w.live.start_stream(None).await.unwrap();
        assert_eq!(offer, OFFER);
        ids.push(id);
    }
    // Installed before it is called, then started on the active tab at the
    // viewport's size.
    assert!(w.fake.evaluated_in(CHROME)[0].contains("window.__bruhLive = live"));
    let chrome = manager_calls(&w.fake);
    assert!(
        chrome.contains(&format!(
            "window.__bruhLive.start({}, \"tab-1\", 1280, 800)",
            js(&ids[0])
        )),
        "{chrome:#?}"
    );
    let stops: Vec<&String> = chrome.iter().filter(|e| e.contains(".stop(")).collect();
    assert_eq!(
        stops,
        [&format!("window.__bruhLive.stop({})", js(&ids[0]))],
        "the oldest gives way, and only it"
    );
    assert!(w.live.answer_stream(&ids[0], "v=0").await.is_err());
    assert!(w.live.switch_stream("never", "tab-1").await.is_err());

    w.live.answer_stream(&ids[4], "v=0 answer").await.unwrap();
    w.live.switch_stream(&ids[4], "tab-1").await.unwrap();
    let chrome = manager_calls(&w.fake);
    for call in [
        format!("window.__bruhLive.answer({}, \"v=0 answer\")", js(&ids[4])),
        format!(
            "window.__bruhLive.show({}, \"tab-1\", 1280, 800)",
            js(&ids[4])
        ),
    ] {
        assert!(chrome.contains(&call), "{call} not in {chrome:#?}");
    }
    // Firefox was asked once whether its chrome can be scripted.
    let probes = || {
        w.fake
            .params_of("browsingContext.getTree")
            .iter()
            .filter(|p| p["moz:scope"] == "chrome")
            .count()
    };
    assert_eq!(probes(), 1);

    w.live.stop_stream(&ids[4]).await.unwrap();
    let evaluated = w.fake.evaluated_in(CHROME).len();
    // Already stopped is stopped.
    w.live.stop_stream(&ids[4]).await.unwrap();
    assert_eq!(w.fake.evaluated_in(CHROME).len(), evaluated);

    // A new Firefox has none of the old one's streams, and is asked afresh.
    ok(&w.browser, json!({ "action": "close" })).await;
    ok(&w.browser, json!({ "action": "screenshot" })).await;
    assert!(w.live.answer_stream(&ids[3], "v=0").await.is_err());
    w.live.start_stream(None).await.unwrap();
    assert_eq!(probes(), 2);

    // A capture Firefox refuses is the caller's error.
    w.fake.throw("__bruhLive.start(", "Error: no such tab");
    let error = w.live.start_stream(None).await.unwrap_err();
    assert!(error.to_string().contains("no such tab"), "{error:#}");
}

// ---------------------------------------------------------------- input

#[tokio::test]
async fn viewer_input_goes_to_the_page_in_batches_focusing_once() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let sent = w.fake.calls().len();

    let pointer = |kind, x, y| Input::Pointer {
        kind,
        x,
        y,
        button: 0,
    };
    let key = |down, key: &str| Input::Key {
        down,
        key: key.into(),
    };
    w.live
        .input(
            None,
            vec![
                pointer(Pointer::Move, 10.4, 20.6),
                pointer(Pointer::Down, 10.4, 20.6),
                // Off the page: held to its edge.
                pointer(Pointer::Up, 5000.0, -3.0),
                Input::Wheel {
                    x: 100.0,
                    y: 100.0,
                    delta_x: 0.0,
                    delta_y: 120.4,
                },
                key(true, "a"),
                key(false, "a"),
                // A key no remote page can be sent joins nothing.
                key(true, "Dead"),
                key(true, "Enter"),
                key(false, "Enter"),
                Input::Text("hi".into()),
            ],
        )
        .await
        .unwrap();

    let calls = &w.fake.calls()[sent..];
    let performed: Vec<&Value> = calls
        .iter()
        .filter(|c| c.method == "input.performActions")
        .map(|c| &c.params)
        .collect();
    assert!(performed.iter().all(|p| p["context"] == "tab-1"));
    let actions: Vec<&Value> = performed.iter().map(|p| &p["actions"]).collect();
    assert_eq!(
        actions,
        [
            &json!([{
                "type": "pointer", "id": "mouse", "parameters": { "pointerType": "mouse" },
                "actions": [
                    { "type": "pointerMove", "x": 10, "y": 21 },
                    { "type": "pointerMove", "x": 10, "y": 21 },
                    { "type": "pointerDown", "button": 0 },
                    { "type": "pointerMove", "x": 1279, "y": 0 },
                    { "type": "pointerUp", "button": 0 },
                ],
            }]),
            &json!([{ "type": "wheel", "id": "wheel", "actions": [
                { "type": "scroll", "x": 100, "y": 100, "deltaX": 0, "deltaY": 120 },
            ] }]),
            &json!([{ "type": "key", "id": "keyboard", "actions": [
                { "type": "keyDown", "value": "a" },
                { "type": "keyUp", "value": "a" },
                { "type": "keyDown", "value": "\u{E007}" },
                { "type": "keyUp", "value": "\u{E007}" },
            ] }]),
            &json!([{ "type": "key", "id": "keyboard", "actions": [
                { "type": "keyDown", "value": "h" },
                { "type": "keyUp", "value": "h" },
                { "type": "keyDown", "value": "i" },
                { "type": "keyUp", "value": "i" },
            ] }]),
        ]
    );
    // Activation is a round trip; input arrives many times a second.
    let activated = |calls: &[bruh_browser::testing::Call]| {
        calls
            .iter()
            .filter(|c| c.method == "browsingContext.activate")
            .count()
    };
    assert_eq!(activated(calls), 1);
    let sent = w.fake.calls().len();
    w.live
        .input(None, vec![pointer(Pointer::Move, 1.0, 1.0)])
        .await
        .unwrap();
    assert_eq!(activated(&w.fake.calls()[sent..]), 0);
    // Moving the pointer is not a step; the page's recorder reports what it did.
    assert_eq!(w.live.status().await.recorded_steps, 0);
}

/// Scrolling the tab can put the frame's origin above and left of the
/// viewport. The visible point then has much larger frame-local coordinates.
#[tokio::test]
async fn scrolled_frame_keeps_its_own_pointer_and_wheel_coordinates() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.fake.answer(
        &bruh_browser::testing::cross_frame_script(150, 300),
        json!({ "type": "array", "value": [
            { "type": "window", "value": { "context": "frame-1" } },
            { "type": "number", "value": 1350 },
            { "type": "number", "value": 1200 },
            { "type": "string", "value": "https://form.test" },
        ] }),
    );
    let pointer = |kind, x, y| Input::Pointer {
        kind,
        x,
        y,
        button: 0,
    };
    // Focus changes only when the click lands, not when it is queued. A
    // first key bundled with that click must follow the new focus.
    let held = w.fake.hold("input.performActions");
    let events = vec![
        pointer(Pointer::Down, 150.0, 300.0),
        pointer(Pointer::Up, 152.0, 305.0),
        Input::Key {
            down: true,
            key: "a".into(),
        },
        Input::Key {
            down: false,
            key: "a".into(),
        },
        Input::Wheel {
            x: 150.0,
            y: 300.0,
            delta_x: 0.0,
            delta_y: -120.0,
        },
    ];
    let live = w.live.clone();
    let input = tokio::spawn(async move { live.input(None, events).await });
    tokio::time::timeout(Duration::from_secs(5), held.arrived())
        .await
        .expect("click");
    w.fake.set_focus("tab-1", Focus::Frame("frame-1".into()));
    w.fake.set_focus("frame-1", Focus::Editable(true));
    held.release();
    assert_eq!(input.await.unwrap().unwrap(), Some(true));
    let calls = w.fake.params_of("input.performActions");
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|p| p["context"] == "frame-1"));
    assert_eq!(
        calls[0]["actions"][0]["actions"],
        json!([
            { "type": "pointerMove", "x": 1350, "y": 1200 },
            { "type": "pointerDown", "button": 0 },
            { "type": "pointerMove", "x": 1352, "y": 1205 },
            { "type": "pointerUp", "button": 0 },
        ])
    );
    assert_eq!(
        calls[1]["actions"][0]["actions"],
        json!([
            { "type": "keyDown", "value": "a" },
            { "type": "keyUp", "value": "a" },
        ])
    );
    assert_eq!(
        calls[2]["actions"][0]["actions"],
        json!([
            { "type": "scroll", "x": 1350, "y": 1200, "deltaX": 0, "deltaY": -120 },
        ])
    );
}

/// Only a wheel left unused by the frame can move the page, and only if
/// the frame is still under the same point after the real wheel was sent.
#[tokio::test]
async fn frame_wheel_chains_only_once_and_only_if_the_frame_stayed_put() {
    use bruh_browser::testing::{chain_wheel_script, cross_frame_script, wheel_end_script};
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let hit = cross_frame_script(150, 300);
    let frame = |y| {
        json!({ "type": "array", "value": [
        { "type": "window", "value": { "context": "frame-1" } },
        { "type": "number", "value": 50 },
        { "type": "number", "value": y },
        { "type": "string", "value": "https://form.test" },
    ] })
    };
    let apply = chain_wheel_script(150, 300, 0, -120);
    for (pass, moved) in [(false, false), (true, true), (true, false)] {
        w.fake.answer(&hit, frame(1200));
        w.fake
            .answer(wheel_end_script(), json!({"type":"boolean", "value":pass}));
        let before = w.fake.calls().len();
        let held = w.fake.hold("input.performActions");
        let live = w.live.clone();
        let input = tokio::spawn(async move {
            live.input(
                None,
                vec![Input::Wheel {
                    x: 150.0,
                    y: 300.0,
                    delta_x: 0.0,
                    delta_y: -120.0,
                }],
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), held.arrived())
            .await
            .expect("wheel");
        if moved {
            w.fake.answer(&hit, frame(1080));
        }
        held.release();
        input.await.unwrap().unwrap();
        let calls = &w.fake.calls()[before..];
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "input.performActions")
                .count(),
            1
        );
        let chained: Vec<_> = calls
            .iter()
            .filter(|c| c.params["expression"] == apply)
            .collect();
        assert_eq!(chained.len(), usize::from(pass && !moved));
        if let Some(call) = chained.first() {
            assert_eq!(call.params["target"]["context"], "tab-1");
        }
    }
}

/// A payment button in a frame from another site: Firefox delivers input
/// sent to the tab to the `<iframe>` element, and the button never hears it.
#[tokio::test]
async fn viewer_input_over_a_frame_from_another_site_goes_into_the_frame() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    // The frame's origin is at (100, 100) in the tab.
    let frame = |x: i64, y: i64| {
        json!({ "type": "array", "value": [
            { "type": "window", "value": { "context": "frame-1" } },
            { "type": "number", "value": x },
            { "type": "number", "value": y },
            { "type": "string", "value": "https://pay.test" },
        ] })
    };
    w.fake.answer(
        &bruh_browser::testing::cross_frame_script(150, 130),
        frame(50, 30),
    );
    w.fake.answer(
        &bruh_browser::testing::cross_frame_script(160, 135),
        frame(60, 35),
    );
    w.fake.set_focus("tab-1", Focus::Frame("frame-1".into()));
    let pointer = |kind, x, y| Input::Pointer {
        kind,
        x,
        y,
        button: 0,
    };
    let sent = w.fake.calls().len();
    w.live
        .input(
            None,
            vec![
                pointer(Pointer::Move, 10.0, 10.0),
                pointer(Pointer::Move, 150.0, 130.0),
                pointer(Pointer::Down, 150.0, 130.0),
            ],
        )
        .await
        .unwrap();
    // Released over the tab: the press holds the gesture in the frame,
    // where its button is down, at the frame's edge.
    w.live
        .input(
            None,
            vec![
                pointer(Pointer::Move, 160.0, 135.0),
                pointer(Pointer::Up, 20.0, 700.0),
            ],
        )
        .await
        .unwrap();
    // Unpressed, the tab under the pointer is the tab again.
    w.live
        .input(None, vec![pointer(Pointer::Move, 20.0, 700.0)])
        .await
        .unwrap();
    w.live
        .input(
            None,
            vec![
                Input::Key {
                    down: true,
                    key: "4".into(),
                },
                Input::Key {
                    down: false,
                    key: "4".into(),
                },
                Input::Text("1".into()),
            ],
        )
        .await
        .unwrap();

    let performed: Vec<(String, Value)> = w.fake.calls()[sent..]
        .iter()
        .filter(|c| c.method == "input.performActions")
        .map(|c| {
            (
                c.params["context"].as_str().unwrap().to_string(),
                c.params["actions"][0]["actions"].clone(),
            )
        })
        .collect();
    let to: Vec<&str> = performed.iter().map(|(to, _)| to.as_str()).collect();
    assert_eq!(
        to,
        ["tab-1", "frame-1", "frame-1", "tab-1", "frame-1", "frame-1"]
    );
    assert_eq!(
        performed[1].1,
        json!([
            { "type": "pointerMove", "x": 50, "y": 30 },
            { "type": "pointerMove", "x": 50, "y": 30 },
            { "type": "pointerDown", "button": 0 },
        ])
    );
    // The frame could not be measured here: held at its top-left only.
    assert_eq!(
        performed[2].1,
        json!([
            { "type": "pointerMove", "x": 60, "y": 35 },
            { "type": "pointerMove", "x": 0, "y": 600 },
            { "type": "pointerUp", "button": 0 },
        ])
    );
    assert_eq!(
        performed[3].1,
        json!([{ "type": "pointerMove", "x": 20, "y": 700 }])
    );
    assert_eq!(
        performed[4].1[0],
        json!({ "type": "keyDown", "value": "4" })
    );
    assert_eq!(
        performed[5].1[0],
        json!({ "type": "keyDown", "value": "1" })
    );
    // Only a tab is ever activated: a frame cannot be.
    let activated = w.fake.params_of("browsingContext.activate");
    assert!(
        activated.iter().all(|p| p["context"] == "tab-1"),
        "{activated:?}"
    );
}

/// A window a page opens while the human drives is shown to them, at the
/// session's viewport, and when the page closes it they are back where they
/// were. The agent is only told: it chooses.
#[tokio::test]
async fn a_window_a_page_opens_is_shown_to_the_human_and_closing_it_returns() {
    let w = watched().await;
    // Not while the agent drives.
    ok(&w.browser, json!({ "action": "screenshot" })).await;
    let mut changes = w.catalog.changes();
    changes.mark_unchanged();
    let agents = w
        .fake
        .window_opened("tab-1", "https://pay.test/agent", "Pay");
    changes.changed().await.unwrap();
    assert_eq!(w.live.status().await.active_tab.as_deref(), Some("tab-1"));
    w.fake.close_tab(&agents);

    w.live.take_control().await.unwrap();
    // Opened from a frame in the tab: the tab's doing.
    w.fake
        .context_created("frame-1", Some("tab-1"), "https://pay.test/button");
    let popup = w
        .fake
        .window_opened("frame-1", "https://pay.test/checkout", "Pay");
    eventually("the window to be shown", async || {
        w.live.status().await.active_tab.as_deref() == Some(popup.as_str())
    })
    .await;
    let pinned = w.fake.params_of("browsingContext.setViewport");
    assert!(
        pinned.iter().any(|p| p["context"] == popup.as_str()),
        "{pinned:?}"
    );
    // Shown once: the human may go back to the tab and stay there.
    w.live
        .input(None, vec![Input::SelectTab("tab-1".into())])
        .await
        .unwrap();
    assert_eq!(w.live.status().await.active_tab.as_deref(), Some("tab-1"));
    w.live
        .input(None, vec![Input::SelectTab(popup.clone())])
        .await
        .unwrap();

    w.fake.close_tab(&popup);
    eventually("the tab that opened it to be shown", async || {
        w.live.status().await.active_tab.as_deref() == Some("tab-1")
    })
    .await;
}

#[tokio::test]
async fn viewer_navigation_is_carried_out_and_recorded_as_the_humans() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.live
        .input(
            None,
            vec![
                Input::Navigate("shop.test/next".into()),
                Input::Back,
                Input::Forward,
                Input::Reload,
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        w.fake.params_of("browsingContext.navigate"),
        [json!({ "context": "tab-1", "url": "https://shop.test/next", "wait": "none" })]
    );
    assert_eq!(
        w.fake.params_of("browsingContext.traverseHistory"),
        [
            json!({ "context": "tab-1", "delta": -1 }),
            json!({ "context": "tab-1", "delta": 1 }),
        ]
    );
    assert_eq!(
        w.fake.params_of("browsingContext.reload"),
        [json!({ "context": "tab-1", "wait": "none" })]
    );
    // The load that follows says where the reload arrived, not a step of its
    // own. The click after it is how a test knows the load was seen.
    w.fake.load("tab-1", "https://shop.test/next");
    w.fake.report(
        "tab-1",
        click_on("https://shop.test/next", "button \"Next\""),
    );
    recorded(&w.live, 5).await;

    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(
        summaries(&activity),
        [
            "Opened https://shop.test/next from the address bar",
            "Went back",
            "Went forward",
            "Reloaded the page",
            "Clicked button \"Next\"",
        ]
    );
    assert_eq!(
        kinds(&activity),
        ["navigate", "back", "forward", "reload", "click"]
    );
    assert_eq!(activity.steps[0].details["url"], "https://shop.test/next");
    assert_eq!(
        activity.steps[3].details["arrived"],
        "https://shop.test/next"
    );
}

/// A back the browser refused (no history) waits for no load: a route the
/// page then moves to on its own is a step, not where the back arrived.
#[tokio::test]
async fn a_refused_back_waits_for_nothing() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.fake.fail("browsingContext.traverseHistory", true);
    assert!(w.live.input(None, vec![Input::Back]).await.is_err());
    w.fake.report(
        "tab-1",
        click_on("https://shop.test/cart#reviews", "tab \"Reviews\""),
    );
    recorded(&w.live, 3).await;
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(
        kinds(&activity),
        ["back", "navigation", "click"],
        "{activity:?}"
    );
    let back = &activity.steps[0];
    assert!(back.details.get("arrived").is_none(), "{back:?}");
    assert!(back.details.get("failed").is_some(), "{back:?}");
}

/// The page being left may report a new address of its own — a route it
/// pushed on the way out. That is not where "went back" went.
#[tokio::test]
async fn the_page_being_left_cannot_say_where_back_went() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.live.input(None, vec![Input::Back]).await.unwrap();
    w.fake.report(
        "tab-1",
        json!({
            "kind": "scroll", "top": true, "url": "https://shop.test/cart#reviews",
            "x": 0, "y": 900,
        }),
    );
    w.fake.load("tab-1", "https://shop.test/prev");
    w.fake.report(
        "tab-1",
        click_on("https://shop.test/prev", "button \"Next\""),
    );
    // The leaving page's address is no step. Its scroll on the way out is
    // the page's own when it comes within a second of the back; on a loaded
    // machine it may come later and be a step. Neither says where back went.
    let activity = activity_through(&w, "Clicked button \"Next\"").await;
    let said: Vec<&str> = activity
        .steps
        .iter()
        .filter(|s| s.kind != "scroll")
        .map(|s| s.summary.as_str())
        .collect();
    assert_eq!(said, ["Went back", "Clicked button \"Next\""]);
    assert_eq!(
        activity.steps[0].details["arrived"],
        "https://shop.test/prev"
    );
}

/// Every navigation the browser refuses says so and waits for nothing: the
/// next address its tab reports is a step of its own, not where it went.
#[tokio::test]
async fn refused_navigations_wait_for_nothing() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    for (method, input, kind) in [
        (
            "browsingContext.navigate",
            Input::Navigate("shop.test/next".into()),
            "navigate",
        ),
        ("browsingContext.traverseHistory", Input::Forward, "forward"),
        ("browsingContext.reload", Input::Reload, "reload"),
    ] {
        w.fake.fail(method, true);
        assert!(w.live.input(None, vec![input]).await.is_err(), "{kind}");
        w.fake.fail(method, false);
        let route = format!("https://shop.test/cart#{kind}");
        w.fake.report("tab-1", click_on(&route, "button \"Pay\""));
        let activity = activity_through(&w, "Clicked button \"Pay\"").await;
        assert_eq!(
            kinds(&activity),
            [kind, "navigation", "click"],
            "{activity:?}"
        );
        let step = &activity.steps[0].details;
        assert!(step.get("failed").is_some() && step.get("arrived").is_none());
    }

    // A new tab opens though its address is refused; the step is that
    // tab's, and it too waits for nothing.
    w.fake.fail("browsingContext.navigate", true);
    let opened = w
        .live
        .input(None, vec![Input::NewTab(Some("example.test".into()))])
        .await;
    assert!(opened.is_err());
    w.fake.fail("browsingContext.navigate", false);
    let tab = w.fake.tabs().pop().unwrap();
    w.fake.load(&tab, "https://elsewhere.test/");
    w.fake
        .report(&tab, click_on("https://elsewhere.test/", "button \"Go\""));
    let activity = activity_through(&w, "Clicked button \"Go\"").await;
    assert_eq!(
        kinds(&activity),
        ["new_tab", "navigation", "click"],
        "{activity:?}"
    );
    let step = &activity.steps[0].details;
    assert!(step.get("failed").is_some() && step.get("arrived").is_none());
}

/// Firefox may say a navigation failed before its reply to the command that
/// began it is read: the failure, set aside, still finds the step.
#[tokio::test]
async fn a_failure_heard_before_the_navigation_reply_still_marks_its_step() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let held = w.fake.hold("browsingContext.navigate");
    let live = w.live.clone();
    let input = tokio::spawn(async move {
        live.input(None, vec![Input::Navigate("unreachable.test".into())])
            .await
    });
    held.arrived().await;
    w.fake
        .navigation_failed("tab-1", "https://unreachable.test");
    // Heard while the step does not yet know its navigation's id.
    observed(&w).await;
    held.release();
    input.await.unwrap().unwrap();
    w.fake.load("tab-1", "https://shop.test/offline");
    w.fake.report(
        "tab-1",
        click_on("https://shop.test/offline", "button \"B\""),
    );
    let activity = activity_through(&w, "Clicked button \"B\"").await;
    assert_eq!(
        kinds(&activity),
        ["navigate", "navigation", "click"],
        "{activity:?}"
    );
    assert_eq!(activity.steps[0].details["failed"], "the page did not load");
}

/// Only the step a command recorded hears what became of it: a command sent
/// in private mode, refused, leaves an older step waiting as it was.
#[tokio::test]
async fn a_navigation_in_private_mode_leaves_older_steps_alone() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.live.input(None, vec![Input::Back]).await.unwrap();
    w.live.set_private(true).unwrap();
    w.fake.fail("browsingContext.traverseHistory", true);
    assert!(w.live.input(None, vec![Input::Back]).await.is_err());
    w.fake.fail("browsingContext.traverseHistory", false);
    w.live.set_private(false).unwrap();
    w.fake.load("tab-1", "https://shop.test/prev");
    w.fake
        .report("tab-1", click_on("https://shop.test/prev", "button \"C\""));
    let activity = activity_through(&w, "Clicked button \"C\"").await;
    assert_eq!(
        kinds(&activity),
        ["back", "private", "click"],
        "{activity:?}"
    );
    let back = &activity.steps[0];
    assert!(back.details.get("failed").is_none(), "{back:?}");
    assert_eq!(back.details["arrived"], "https://shop.test/prev");
}

/// A load that began and then failed says so on the step it belongs to,
/// matched by the navigation's id (Firefox reports a normalised address): an
/// earlier load abandoned for the human's newer one fails too, and is not
/// theirs.
#[tokio::test]
async fn a_load_that_fails_marks_only_its_own_step() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.live
        .input(None, vec![Input::Navigate("shop.test/next".into())])
        .await
        .unwrap();
    w.fake
        .navigation_failed("tab-1", "https://shop.test/abandoned");
    w.fake.load("tab-1", "https://shop.test/next");
    w.fake
        .report("tab-1", click_on("https://shop.test/next", "button \"A\""));
    let first = activity_through(&w, "Clicked button \"A\"").await;
    assert_eq!(kinds(&first), ["navigate", "click"], "{first:?}");
    assert!(first.steps[0].details.get("failed").is_none());
    assert_eq!(first.steps[0].details["arrived"], "https://shop.test/next");

    w.live
        .input(None, vec![Input::Navigate("unreachable.test".into())])
        .await
        .unwrap();
    w.fake
        .navigation_failed("tab-1", "https://unreachable.test");
    // What the tab does next is a step of its own, not where that went.
    w.fake.load("tab-1", "https://shop.test/offline");
    w.fake.report(
        "tab-1",
        click_on("https://shop.test/offline", "button \"B\""),
    );
    let second = activity_through(&w, "Clicked button \"B\"").await;
    assert_eq!(
        kinds(&second),
        ["navigate", "navigation", "click"],
        "{second:?}"
    );
    assert_eq!(second.steps[0].details["failed"], "the page did not load");
    assert!(second.steps[0].details.get("arrived").is_none());
}

/// The human's own addresses are clipped like the page's: one typed into the
/// address bar, a new tab's, a tab switched to, a marked page's. Firefox is
/// still sent the whole address; only the record is bounded.
#[tokio::test]
async fn the_humans_own_addresses_are_clipped_too() {
    let w = watched().await;
    let huge = |host: &str| format!("https://{host}/?r={}", "a".repeat(60 * 1024));
    w.fake.set_page("tab-1", &huge("marked.test"), "Marked");
    let other = w.fake.open_tab(&huge("other.test"), "Other");
    w.live.take_control().await.unwrap();
    w.live.mark("here", None).await.unwrap();
    w.live
        .input(
            None,
            vec![
                Input::Navigate(huge("typed.test")),
                Input::NewTab(Some(huge("new.test"))),
                Input::SelectTab(other),
            ],
        )
        .await
        .unwrap();
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&activity), ["mark", "navigate", "new_tab", "tab"]);
    for (step, host) in
        activity
            .steps
            .iter()
            .zip(["marked.test", "typed.test", "new.test", "other.test"])
    {
        let url = step.details["url"].as_str().unwrap();
        assert!(url.starts_with(&format!("https://{host}/?r=aaa")), "{url}");
        assert_eq!(url.chars().count(), URL_MAX, "{}", step.kind);
        assert!(
            step.summary.chars().count() < URL_MAX + 50,
            "{}: {} characters",
            step.kind,
            step.summary.chars().count()
        );
    }
    let sent = w.fake.params_of("browsingContext.navigate");
    assert_eq!(sent[0]["url"], huge("typed.test"));
    assert_eq!(sent[1]["url"], huge("new.test"));
}

/// Whether a handback was a takeover is what was recorded under control,
/// not whether control was taken: marks made while the agent drove stay
/// marks across an empty takeover, and a takeover whose only steps are a
/// mark, or a private-mode gap, is still a takeover.
#[tokio::test]
async fn a_takeover_is_what_was_recorded_under_control() {
    let w = watched().await;
    let returned = "took control of your browser and did the above. They have handed it back";
    ok(&w.browser, json!({ "action": "screenshot" })).await;

    w.live.mark("while it drove", None).await.unwrap();
    w.live.take_control().await.unwrap();
    w.live.release_control().await.unwrap();
    let marks = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&marks), ["mark"]);
    assert!(!marks.taken, "{marks:?}");
    assert!(
        marks
            .prompt_block()
            .contains("marked the above moments while you drove it")
    );

    w.live.take_control().await.unwrap();
    w.live.mark("under control", None).await.unwrap();
    w.live.release_control().await.unwrap();
    let marked = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&marked), ["mark"]);
    assert!(marked.taken, "{marked:?}");
    assert!(marked.prompt_block().contains(returned));

    w.live.take_control().await.unwrap();
    w.live.set_private(true).unwrap();
    w.live.set_private(false).unwrap();
    w.live.release_control().await.unwrap();
    let gap = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&gap), ["private"]);
    assert!(gap.taken, "{gap:?}");
    assert!(gap.prompt_block().contains(returned));
}

/// After a click the viewer learns whether it left focus somewhere to type,
/// so a phone can raise its keyboard: followed into frames, and nowhere
/// whenever the page will not say. Input with no click in it asks nothing.
#[tokio::test]
async fn a_click_says_whether_it_left_somewhere_to_type() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let pointer = |kind| Input::Pointer {
        kind,
        x: 10.0,
        y: 10.0,
        button: 0,
    };
    let click = || vec![pointer(Pointer::Down), pointer(Pointer::Up)];
    let asked = || w.fake.focus_asked();

    w.fake.set_focus("tab-1", Focus::Editable(true));
    assert_eq!(w.live.input(None, click()).await.unwrap(), Some(true));
    w.fake.set_focus("tab-1", Focus::Editable(false));
    assert_eq!(w.live.input(None, click()).await.unwrap(), Some(false));
    assert_eq!(asked(), ["tab-1", "tab-1"]);

    // In a frame: asked again in the frame's own context.
    w.fake.set_focus("tab-1", Focus::Frame("frame-1".into()));
    w.fake.set_focus("frame-1", Focus::Editable(true));
    assert_eq!(w.live.input(None, click()).await.unwrap(), Some(true));
    assert_eq!(asked()[2..], ["tab-1", "frame-1"]);
    w.fake.set_focus("frame-1", Focus::Editable(false));
    assert_eq!(w.live.input(None, click()).await.unwrap(), Some(false));
    // A frame, or a page, that will not answer has nowhere to type.
    w.fake.set_focus("frame-1", Focus::Unreadable);
    assert_eq!(w.live.input(None, click()).await.unwrap(), Some(false));
    w.fake.set_focus("tab-1", Focus::Unreadable);
    assert_eq!(w.live.input(None, click()).await.unwrap(), Some(false));
    // Frames inside frames without end: the question stops.
    w.fake.set_focus("tab-1", Focus::Frame("tab-1".into()));
    let before = asked().len();
    assert_eq!(w.live.input(None, click()).await.unwrap(), Some(false));
    let more = asked().len() - before;
    assert!((2..=10).contains(&more), "asked {more} times");

    // No click: nothing to ask.
    let before = asked().len();
    let unclicked = w
        .live
        .input(
            None,
            vec![
                pointer(Pointer::Move),
                pointer(Pointer::Down),
                Input::Key {
                    down: true,
                    key: "a".into(),
                },
                Input::Text("x".into()),
            ],
        )
        .await
        .unwrap();
    assert_eq!(unclicked, None);
    assert_eq!(asked().len(), before);
}

/// A navigation has arrived once its document commits, though a slow image
/// holds `load` back for seconds, or for ever if the human moves on first:
/// where the page they then submit takes them is a step of its own.
#[tokio::test]
async fn a_navigation_arrives_when_its_page_commits() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.live.input(None, vec![Input::Back]).await.unwrap();
    w.fake.committed("tab-1", "https://shop.test/a");
    let on_a = "https://shop.test/a";
    w.fake.report("tab-1", click_on(on_a, "textbox \"Search\""));
    w.fake.report(
        "tab-1",
        json!({ "kind": "submit", "top": true, "url": on_a, "target": "form \"Search\"" }),
    );
    // /a never finished loading: the form took the human on first.
    w.fake.committed("tab-1", "https://shop.test/b?q=shoes");
    w.fake.load("tab-1", "https://shop.test/b?q=shoes");
    let activity = activity_through(&w, "Page navigated to https://shop.test/b?q=shoes").await;
    assert_eq!(
        summaries(&activity),
        [
            "Went back",
            "Clicked textbox \"Search\"",
            "Submitted form \"Search\"",
            "Page navigated to https://shop.test/b?q=shoes",
        ]
    );
    assert_eq!(activity.steps[0].details["arrived"], on_a);
}

/// A redirect, or a page settling its own address as it lands, is the same
/// arrival, told once as where it ended up; for the human's own step too.
#[tokio::test]
async fn a_redirect_and_a_settling_address_are_one_arrival() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.fake.report("tab-1", click("link \"to b\""));
    w.fake.committed("tab-1", "https://shop.test/b");
    w.fake.history_updated("tab-1", "https://shop.test/b-final");
    w.fake.load("tab-1", "https://shop.test/b-final");
    let followed = activity_through(&w, "Page navigated to https://shop.test/b-final").await;
    assert_eq!(
        summaries(&followed),
        [
            "Clicked link \"to b\"",
            "Page navigated to https://shop.test/b-final"
        ]
    );
    assert_eq!(
        followed.steps[1].details["url"],
        "https://shop.test/b-final"
    );

    w.live.input(None, vec![Input::Back]).await.unwrap();
    w.fake.committed("tab-1", "https://shop.test/a");
    w.fake
        .history_updated("tab-1", "https://shop.test/a?restored");
    w.fake.report(
        "tab-1",
        click_on("https://shop.test/a?restored", "button \"Pay\""),
    );
    let back = activity_through(&w, "Clicked button \"Pay\"").await;
    assert_eq!(summaries(&back), ["Went back", "Clicked button \"Pay\""]);
    assert_eq!(
        back.steps[0].details["arrived"],
        "https://shop.test/a?restored"
    );
}

/// A failed request is a step when the page was waiting for it: not one
/// Firefox abandoned because the page was left or reloaded, nor a beacon or
/// ping sent on the way out that nobody waits for.
#[tokio::test]
async fn only_requests_the_page_waited_for_fail_as_steps() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let refused = "NS_ERROR_CONNECTION_REFUSED";
    for (request, error) in [
        // Left behind by a reload or a navigation.
        (
            json!({ "url": "https://shop.test/slow.png", "method": "GET",
                    "initiatorType": "img", "destination": "image" }),
            "NS_BINDING_ABORTED",
        ),
        // A beacon as Firefox describes one, its initiator null or absent.
        (
            json!({ "url": "https://shop.test/beacon", "method": "POST",
                    "initiatorType": null, "destination": "" }),
            refused,
        ),
        (
            json!({ "url": "https://shop.test/beacon", "method": "POST", "destination": "" }),
            refused,
        ),
        // And as the spec names them.
        (
            json!({ "url": "https://shop.test/beacon", "method": "POST", "initiatorType": "beacon" }),
            refused,
        ),
        (
            json!({ "url": "https://shop.test/ping", "method": "POST", "initiatorType": "ping" }),
            refused,
        ),
        // What the page asked for itself, whatever the method.
        (
            json!({ "url": "https://api.shop.test/cart", "method": "GET",
                    "initiatorType": "fetch", "destination": "" }),
            refused,
        ),
        (
            json!({ "url": "https://api.shop.test/order", "method": "POST",
                    "initiatorType": "fetch", "destination": "" }),
            refused,
        ),
        // Nothing says who asked, but it is no beacon: beacons are POSTs.
        (
            json!({ "url": "https://api.shop.test/stock", "method": "GET", "destination": "" }),
            refused,
        ),
    ] {
        w.fake.request_failed("tab-1", request, error);
    }
    w.fake.report("tab-1", click("button \"Pay\""));
    let activity = activity_through(&w, "Clicked button \"Pay\"").await;
    assert_eq!(
        summaries(&activity),
        [
            "Request failed: GET https://api.shop.test/cart (NS_ERROR_CONNECTION_REFUSED)",
            "Request failed: POST https://api.shop.test/order (NS_ERROR_CONNECTION_REFUSED)",
            "Request failed: GET https://api.shop.test/stock (NS_ERROR_CONNECTION_REFUSED)",
            "Clicked button \"Pay\"",
        ]
    );
}

/// CORS is a page-read error even when the response was HTTP 200. If Firefox
/// doesn't give a numeric status, a number in the URL is not one. Grouping by
/// site still works, without copying the resource URL into either kind of step.
#[tokio::test]
async fn cors_notices_keep_only_explicit_http_statuses() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let prefix = "Cross-Origin Request Blocked: The Same Origin Policy disallows reading the remote resource at";
    let normal_reason = "CORS request did not succeed";
    let mismatch = "header does not match ‘other). Status code: example’";
    let missing = "CORS header ‘Access-Control-Allow-Origin’ missing";
    let query = "x".repeat(VALUE_MAX);
    let url = format!("https://api.shop.test/fixture-only?example=403&long={query}");
    let unknown = "HTTP status unknown";
    let cases = [
        (normal_reason, " Status code: 200.", "reported HTTP 200"),
        (normal_reason, " Status code: 100.", "reported HTTP 100"),
        (normal_reason, " Status code: 599.", "reported HTTP 599"),
        (missing, " Status code: 503.", "reported HTTP 503"),
        (normal_reason, "", unknown),
        (normal_reason, " Status code: 600.", unknown),
        (normal_reason, " Status code: 0200.", unknown),
        (normal_reason, " Status code: 099.", unknown),
        (normal_reason, " Status code: 0.", unknown),
        (mismatch, "", unknown),
        (mismatch, " Status code: 503.", "reported HTTP 503"),
    ];
    for (reason, suffix, _) in cases {
        w.fake.javascript_error(
            "tab-1",
            &format!("{prefix} {url}. (Reason: {reason}).{suffix}"),
        );
    }
    let long_host = format!("{}.shop.test", "a.".repeat(50).trim_end_matches('.'));
    let long_reason = format!("CORS reason {}", "b".repeat(VALUE_MAX));
    w.fake.javascript_error(
        "tab-1",
        &format!(
            "{prefix} https://{long_host}/fixture-only. (Reason: {long_reason}). Status code: 503."
        ),
    );
    w.fake.javascript_error(
        "tab-1",
        &format!("{prefix} https://cdn.other.test/fixture-only. (Reason: {normal_reason}). Status code: (null)."),
    );
    // Identical text echoed through the page’s Console API is not a browser report.
    let echo = format!("{prefix} {url}. (Reason: {missing}). Status code: 503.");
    w.fake.console("tab-1", "error", &echo);
    let localized = format!("Blocage d’une requête multiorigine : {url}. Code d’état : 503.");
    w.fake.javascript_error("tab-1", &localized);
    w.fake.report("tab-1", click("button \"Done\""));
    let activity = activity_through(&w, "Clicked button \"Done\"").await;
    let (steps, tail) = activity.steps.split_at(cases.len());
    for (step, (reason, _, status)) in steps.iter().zip(cases) {
        let notice = format!("Cross-Origin Request Blocked ({status}) on api.shop.test: {reason}");
        assert_eq!(step.kind, "console");
        assert_eq!(step.details["message"], notice);
        assert_eq!(step.summary, format!("Console error: {notice}"));
    }
    let [bounded, elsewhere, page, other_locale, click] = tail else {
        panic!("unexpected handback steps: {:?}", kinds(&activity));
    };
    assert_eq!(bounded.kind, "console");
    let message = bounded.details["message"].as_str().unwrap();
    assert!(message.chars().count() <= VALUE_MAX);
    assert!(message.contains("reported HTTP 503"));
    assert!(message.contains(": CORS reason "));
    assert!(!message.contains(&long_host));
    assert_eq!(elsewhere.kind, "elsewhere");
    assert_eq!(
        elsewhere.details["first"]["cdn.other.test"],
        format!("Cross-Origin Request Blocked ({unknown}) on cdn.other.test: {normal_reason}")
    );
    for (step, raw) in [(page, echo), (other_locale, localized)] {
        let clipped: String = raw.chars().take(VALUE_MAX - 1).chain(['…']).collect();
        assert_eq!(step.kind, "console");
        assert_eq!(step.details["message"], clipped);
        assert_eq!(step.summary, format!("Console error: {clipped}"));
    }
    assert_eq!(click.kind, "click");
    assert!(
        !serde_json::to_string(&activity.steps[..steps.len() + 2])
            .unwrap()
            .contains("fixture-only")
    );
}

/// What fails on other sites is counted by host in one step: a tracker's
/// requests and an ad script's errors do not bury what the human did, and a
/// page's own API on another domain still shows by name. The browser turning
/// away a cookie is no step at all. What fails on the page's own site, a
/// subdomain included, is a step of its own.
#[tokio::test]
async fn diagnostics_from_other_sites_are_counted_together() {
    let w = watched().await;
    let page = "https://app.example.com/login";
    w.fake.set_page("tab-1", page, "Log in");
    w.live.take_control().await.unwrap();
    let refused = "NS_ERROR_CONNECTION_REFUSED";
    w.fake
        .fetch_error("tab-1", "GET", "https://api.example.com/session", refused);
    w.fake
        .fetch_error("tab-1", "GET", "https://log.optimizely.com/event", refused);
    let error = |text: &str, script: &str| {
        w.fake.push(
            "log.entryAdded",
            json!({
                "type": "javascript", "level": "error", "text": text, "timestamp": 0,
                "source": { "realm": "realm-tab-1", "context": "tab-1" },
                "stackTrace": { "callFrames": [{
                    "url": script, "functionName": "", "lineNumber": 1, "columnNumber": 1,
                }] },
            }),
        );
    };
    error(
        "TypeError: window.adSlot is null",
        "https://cdn.adnetwork.test/x.js",
    );
    w.fake.javascript_error(
        "tab-1",
        "Cross-Origin Request Blocked: The Same Origin Policy disallows reading the remote \
         resource at https://log.optimizely.com/event. (Reason: CORS request did not succeed).",
    );
    let page_console = "Could not load https://assets.widget.test/embed.js";
    w.fake.console("tab-1", "error", page_console);
    w.fake.console(
        "tab-1",
        "error",
        "Cookie \u{201c}optimizelyEndUserId\u{201d} has been rejected because it is in a \
         cross-site context and its \u{201c}SameSite\u{201d} is \u{201c}Lax\u{201d}.",
    );
    error(
        "TypeError: form is undefined",
        "https://static.example.com/app.js",
    );
    w.fake.report("tab-1", click_on(page, "button \"Log in\""));
    let activity = activity_through(&w, "Clicked button \"Log in\"").await;
    assert_eq!(
        summaries(&activity),
        [
            "Request failed: GET https://api.example.com/session (NS_ERROR_CONNECTION_REFUSED)",
            "Requests or scripts on other sites failed: log.optimizely.com \u{d7}2, \
             assets.widget.test \u{d7}1, cdn.adnetwork.test \u{d7}1",
            "Console error: TypeError: form is undefined",
            "Clicked button \"Log in\"",
        ]
    );
    // What each host said first is kept, word for word: a script's error,
    // and the request that failed.
    let first = &activity.steps[1].details["first"];
    assert_eq!(first["assets.widget.test"], page_console);
    assert_eq!(
        first["cdn.adnetwork.test"],
        "TypeError: window.adSlot is null"
    );
    assert_eq!(
        first["log.optimizely.com"],
        "GET https://log.optimizely.com/event (NS_ERROR_CONNECTION_REFUSED)"
    );
}

/// The step about other sites sits after what the human did before its
/// latest failure: a tracker failing on the click that set it off is not
/// told ahead of that click.
#[tokio::test]
async fn failures_elsewhere_are_told_after_what_came_before_the_latest() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let refused = "NS_ERROR_CONNECTION_REFUSED";
    w.fake
        .fetch_error("tab-1", "GET", "https://log.optimizely.com/view", refused);
    w.fake.report("tab-1", click("button \"Pay\""));
    w.fake
        .fetch_error("tab-1", "GET", "https://log.optimizely.com/pay", refused);
    w.fake.report("tab-1", click("button \"Done\""));
    let activity = activity_through(&w, "Clicked button \"Done\"").await;
    assert_eq!(
        summaries(&activity),
        [
            "Clicked button \"Pay\"",
            "Requests or scripts on other sites failed: log.optimizely.com \u{d7}2",
            "Clicked button \"Done\"",
        ]
    );
}

/// A navigation that fails is the human's way, whatever site it was going
/// to: a link to another site that cannot be reached is a step of its own,
/// with its address and error, not one more failure among other sites'.
/// Firefox marks such a request `document`. A frame's document has a
/// navigation id too (real Firefox: destination `iframe`), and is the page's
/// neighbour: counted like what the page fetched from another site.
#[tokio::test]
async fn a_navigation_to_another_site_that_fails_is_a_step_of_its_own() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let unknown = "NS_ERROR_UNKNOWN_HOST";
    w.fake.report("tab-1", click("link \"Partner shop\""));
    w.fake.navigation_request_failed(
        "tab-1",
        json!({ "url": "https://ads.other.test/frame", "method": "GET",
                "initiatorType": "iframe", "destination": "iframe" }),
        unknown,
    );
    w.fake.request_failed(
        "tab-1",
        json!({ "url": "https://shop.other.test/", "method": "GET",
                "initiatorType": null, "destination": "document" }),
        unknown,
    );
    w.fake.report("tab-1", click("link \"Help\""));
    w.fake.request_failed(
        "tab-1",
        json!({ "url": "https://help.elsewhere.test/", "method": "GET",
                "initiatorType": null, "destination": "document" }),
        unknown,
    );
    w.fake.fetch_error(
        "tab-1",
        "GET",
        "https://log.optimizely.com/event",
        "NS_ERROR_CONNECTION_REFUSED",
    );
    w.fake.report("tab-1", click("button \"Pay\""));
    let activity = activity_through(&w, "Clicked button \"Pay\"").await;
    assert_eq!(
        summaries(&activity),
        [
            "Clicked link \"Partner shop\"",
            "Could not load https://shop.other.test/ (NS_ERROR_UNKNOWN_HOST)",
            "Clicked link \"Help\"",
            "Could not load https://help.elsewhere.test/ (NS_ERROR_UNKNOWN_HOST)",
            "Requests or scripts on other sites failed: ads.other.test \u{d7}1, \
             log.optimizely.com \u{d7}1",
            "Clicked button \"Pay\"",
        ]
    );
}

/// A page the tab could not load is told even when the page has used up the
/// allowance for diagnostics: it is the human's way, not one more error.
#[tokio::test]
async fn a_page_that_would_not_load_is_told_however_much_the_page_complained() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    for n in 0..25 {
        w.fake
            .console("tab-1", "error", &format!("TypeError: loop {n}"));
    }
    w.fake.report("tab-1", click("link \"Partner shop\""));
    w.fake.request_failed(
        "tab-1",
        json!({ "url": "https://shop.other.test/", "method": "GET",
                "initiatorType": null, "destination": "document" }),
        "NS_ERROR_UNKNOWN_HOST",
    );
    w.fake.report("tab-1", click("button \"Pay\""));
    let activity = activity_through(&w, "Clicked button \"Pay\"").await;
    let failed: Vec<&str> = activity
        .steps
        .iter()
        .filter(|s| s.kind == "load_failed")
        .map(|s| s.summary.as_str())
        .collect();
    assert_eq!(
        failed,
        ["Could not load https://shop.other.test/ (NS_ERROR_UNKNOWN_HOST)"],
        "{:?}",
        summaries(&activity)
    );
    assert!(
        activity.omitted >= 5,
        "the console errors past the allowance"
    );
}

/// Nothing that fails on another site while nobody records reaches a
/// handback: not while the agent drives, once a load has said where its tab
/// is, nor after the human handed control back. The agent's own noise is no
/// takeover.
#[tokio::test]
async fn what_fails_elsewhere_while_nobody_records_is_no_handback() {
    let w = watched().await;
    ok(&w.browser, json!({ "action": "screenshot" })).await;
    let fail_elsewhere = || {
        w.fake.fetch_error(
            "tab-1",
            "GET",
            "https://log.optimizely.com/event",
            "NS_ERROR_CONNECTION_REFUSED",
        );
        w.fake.push(
            "log.entryAdded",
            json!({
                "type": "javascript", "level": "error", "text": "TypeError: adSlot is null",
                "timestamp": 0, "source": { "realm": "realm-tab-1", "context": "tab-1" },
                "stackTrace": { "callFrames": [{
                    "url": "https://cdn.adnetwork.test/x.js", "functionName": "",
                    "lineNumber": 1, "columnNumber": 1,
                }] },
            }),
        );
    };
    let nothing_handed_back = async || {
        observed(&w).await;
        assert_eq!(w.live.status().await.recorded_steps, 0);
        assert!(w.catalog.take_activity("root").await.is_none());
    };

    // The agent drives, and its page loads: the tab is placed, so what fails
    // on another site is known to be elsewhere.
    let mut changes = w.catalog.changes();
    changes.mark_unchanged();
    w.fake.load("tab-1", "https://shop.test/cart");
    tokio::time::timeout(Duration::from_secs(5), changes.changed())
        .await
        .expect("the observer never saw the load")
        .unwrap();
    fail_elsewhere();
    nothing_handed_back().await;

    // A takeover that recorded nothing, handed back: where the tabs are is
    // still known.
    w.live.take_control().await.unwrap();
    w.live.release_control().await.unwrap();
    fail_elsewhere();
    nothing_handed_back().await;
}

/// The human may act on the page a navigation reached before its load event
/// fires: the step still learns where it arrived.
#[tokio::test]
async fn a_step_learns_where_it_arrived_though_the_human_acted_first() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    w.live.input(None, vec![Input::Back]).await.unwrap();
    w.fake.report(
        "tab-1",
        click_on("https://shop.test/login", "textbox \"Email\""),
    );
    w.fake.load("tab-1", "https://shop.test/login");
    w.fake.report(
        "tab-1",
        click_on("https://shop.test/login", "button \"Next\""),
    );
    recorded(&w.live, 3).await;
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(
        summaries(&activity),
        [
            "Went back",
            "Clicked textbox \"Email\"",
            "Clicked button \"Next\""
        ]
    );
    assert_eq!(
        activity.steps[0].details["arrived"],
        "https://shop.test/login"
    );
}

#[tokio::test]
async fn viewer_tabs_open_switch_and_close_with_somewhere_left_to_look() {
    let w = watched().await;
    w.live.take_control().await.unwrap();

    w.live
        .input(None, vec![Input::NewTab(Some("example.test".into()))])
        .await
        .unwrap();
    // Pinned to the agent's viewport, so frames and coordinates agree.
    assert_eq!(
        w.fake
            .params_of("browsingContext.setViewport")
            .last()
            .unwrap()["context"],
        "tab-2"
    );
    assert_eq!(
        w.fake.params_of("browsingContext.navigate"),
        [json!({ "context": "tab-2", "url": "https://example.test", "wait": "none" })]
    );
    assert_eq!(
        w.fake.params_of("browsingContext.activate").last().unwrap()["context"],
        "tab-2"
    );
    assert_eq!(w.live.status().await.active_tab.as_deref(), Some("tab-2"));

    // A blank address opens a blank tab, not a navigation to nowhere.
    w.live
        .input(None, vec![Input::NewTab(Some("  ".into()))])
        .await
        .unwrap();
    assert_eq!(w.fake.count("browsingContext.navigate"), 1);
    assert_eq!(w.live.status().await.active_tab.as_deref(), Some("tab-3"));

    w.live
        .input(None, vec![Input::SelectTab("tab-1".into())])
        .await
        .unwrap();
    assert_eq!(
        w.fake.params_of("browsingContext.activate").last().unwrap()["context"],
        "tab-1"
    );
    assert_eq!(w.live.status().await.active_tab.as_deref(), Some("tab-1"));

    // Closing a tab in the background leaves the human where they are.
    let activations = w.fake.count("browsingContext.activate");
    w.live
        .input(None, vec![Input::CloseTab("tab-3".into())])
        .await
        .unwrap();
    assert_eq!(w.fake.count("browsingContext.activate"), activations);
    assert_eq!(w.live.status().await.active_tab.as_deref(), Some("tab-1"));
    // Closing the one they look at moves them to the first tab left.
    w.live
        .input(None, vec![Input::CloseTab("tab-1".into())])
        .await
        .unwrap();
    assert_eq!(
        w.fake.params_of("browsingContext.close"),
        [json!({ "context": "tab-3" }), json!({ "context": "tab-1" }),]
    );
    assert_eq!(w.fake.tabs(), ["tab-2"]);
    assert_eq!(
        w.fake.params_of("browsingContext.activate").last().unwrap()["context"],
        "tab-2"
    );
    let status = w.live.status().await;
    assert_eq!(status.active_tab.as_deref(), Some("tab-2"));
    assert_eq!(status.tabs.len(), 1);

    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(
        summaries(&activity),
        [
            "Opened a new tab at https://example.test",
            "Opened a new tab",
            "Switched to the tab at https://shop.test/cart",
            "Closed a tab",
            "Closed a tab",
        ]
    );
    assert_eq!(
        kinds(&activity),
        ["new_tab", "new_tab", "tab", "close_tab", "close_tab"]
    );
}

#[tokio::test]
async fn a_mark_saves_a_screenshot_except_in_private_mode() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let files = || {
        std::fs::read_dir(w.fake.shots())
            .map(|dir| dir.count())
            .unwrap_or(0)
    };

    w.live.mark("  look here  ", None).await.unwrap();
    assert_eq!(files(), 1);
    assert_eq!(
        w.fake
            .params_of("browsingContext.captureScreenshot")
            .last()
            .unwrap()["format"]["type"],
        "image/png"
    );

    w.live.set_private(true).unwrap();
    let captures = w.fake.count("browsingContext.captureScreenshot");
    w.live.mark("my card number", None).await.unwrap();
    assert_eq!(
        w.fake.count("browsingContext.captureScreenshot"),
        captures,
        "private mode photographed the page"
    );
    assert_eq!(files(), 1, "private mode saved a screenshot");
    w.live.set_private(false).unwrap();

    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&activity), ["mark", "private"]);
    let mark = &activity.steps[0];
    assert_eq!(mark.summary, "Marked this moment: look here");
    assert_eq!(mark.details["note"], "look here");
    assert_eq!(mark.details["url"], "https://shop.test/cart");
    let shot = mark.details["screenshot"].as_str().unwrap();
    assert!(
        std::path::Path::new(shot).starts_with(w.fake.shots()),
        "{shot}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(w.fake.shots())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(shot).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(
        std::fs::read(shot).unwrap(),
        base64::engine::general_purpose::STANDARD
            .decode(bruh_browser::testing::PNG)
            .unwrap()
    );
    assert_eq!(
        activity.steps[1].summary,
        "Private mode was on: 1 step(s) were not recorded"
    );
    assert!(!summaries(&activity).concat().contains("card"));
}

/// Private mode that begins while a mark's screenshot is being taken keeps
/// that screenshot off the disk too.
#[tokio::test]
async fn private_mode_begun_during_a_marks_screenshot_keeps_nothing_of_it() {
    let w = watched().await;
    w.live.take_control().await.unwrap();
    let held = w.fake.hold("browsingContext.captureScreenshot");
    let live = w.live.clone();
    let marking = tokio::spawn(async move { live.mark("my card", None).await });
    held.arrived().await;
    w.live.set_private(true).unwrap();
    held.release();
    marking.await.unwrap().unwrap();

    let kept = std::fs::read_dir(w.fake.shots())
        .map(|dir| dir.count())
        .unwrap_or(0);
    assert_eq!(kept, 0, "a screenshot of a private moment was kept");
    w.live.set_private(false).unwrap();
    let activity = w.catalog.take_activity("root").await.unwrap();
    assert_eq!(kinds(&activity), ["private"]);
    assert_eq!(activity.steps[0].details["unrecorded"], 1);
}

// ---------------------------------------------------------------- catalog

/// A viewer's `Watch` refreshes on catalog revisions: a launch, a tab the
/// agent switched to and a close must each bump it, and an action on the same
/// tab need not.
#[tokio::test]
async fn the_catalog_says_when_a_browser_starts_switches_tab_or_closes() {
    let w = watched().await;
    w.fake.open_tab("https://b.test/", "B");
    let mut changes = w.catalog.changes();
    changes.mark_unchanged();

    ok(&w.browser, json!({ "action": "screenshot" })).await;
    assert!(changes.has_changed().unwrap(), "a launch went unannounced");
    changes.mark_unchanged();

    ok(&w.browser, json!({ "action": "screenshot" })).await;
    assert!(
        !changes.has_changed().unwrap(),
        "nothing a viewer shows changed"
    );

    ok(&w.browser, json!({ "action": "screenshot", "tab": 1 })).await;
    assert!(
        changes.has_changed().unwrap(),
        "a tab switch went unannounced"
    );
    changes.mark_unchanged();
    assert_eq!(w.live.status().await.active_tab.as_deref(), Some("tab-2"));

    ok(&w.browser, json!({ "action": "screenshot", "tab": 1 })).await;
    assert!(!changes.has_changed().unwrap());

    // Viewers map input onto the viewport.
    ok(
        &w.browser,
        json!({ "action": "set_viewport", "viewport": "1024x768", "tab": 1 }),
    )
    .await;
    assert!(
        changes.has_changed().unwrap(),
        "a new viewport went unannounced"
    );
    changes.mark_unchanged();
    assert_eq!(w.live.status().await.viewport, (1024, 768));

    ok(&w.browser, json!({ "action": "close" })).await;
    assert!(changes.has_changed().unwrap(), "a close went unannounced");
    assert!(!w.live.status().await.running);
}
