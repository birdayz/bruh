use super::*;
use bruh_core::tool::Tool;

fn step(kind: &str, target: &str) -> Step {
    Step::new(
        kind,
        format!("{kind} {target}"),
        [("target", json!(target))],
    )
}

fn human() -> Shared {
    let shared = Shared::new(None);
    let mut state = shared.lock();
    state.human = true;
    state.recording = true;
    drop(state);
    shared
}

fn summaries(shared: &Shared) -> Vec<String> {
    shared
        .lock()
        .trace
        .steps
        .iter()
        .map(|s| s.summary.clone())
        .collect()
}

#[test]
fn a_field_typed_into_in_bursts_is_one_edit_and_a_scroll_comes_to_rest_once() {
    let mut trace = Trace::default();
    trace.push(step("input", "textbox \"Search\""));
    let mut later = step("input", "textbox \"Search\"");
    later.summary = "Typed \"shoes\"".into();
    trace.push(later);
    trace.push(step("input", "textbox \"Size\""));
    trace.push(step("scroll", "page"));
    trace.push(step("scroll", "page"));
    let kinds: Vec<_> = trace
        .steps
        .iter()
        .map(|s| (s.kind.as_str(), s.summary.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("input", "Typed \"shoes\""),
            ("input", "input textbox \"Size\""),
            ("scroll", "scroll page"),
        ]
    );
}

#[test]
fn a_page_scrolling_itself_on_arrival_is_not_the_human_scrolling() {
    let mut trace = Trace::default();
    trace.push(Step::new("navigate", "Opened #details".into(), []).within("tab"));
    trace.push(step("scroll", "page").within("tab"));
    assert_eq!(trace.steps.len(), 1, "the anchor jump is the navigation's");
    // Scrolling another tab is the human's, however soon.
    trace.push(step("scroll", "page").within("other"));
    assert_eq!(trace.steps.len(), 2);
    // So is scrolling this one later.
    trace.steps.truncate(1);
    trace.steps[0].t = 0;
    trace.started = Some(Instant::now() - Duration::from_secs(2));
    trace.push(step("scroll", "page").within("tab"));
    assert_eq!(trace.steps.len(), 2);
}

#[test]
fn a_double_click_replaces_the_two_clicks_the_browser_also_reports() {
    let mut trace = Trace::default();
    trace.push(step("click", "row"));
    trace.push(step("click", "cell"));
    trace.push(step("click", "cell"));
    trace.push(step("dblclick", "cell"));
    let kinds: Vec<_> = trace.steps.iter().map(|s| s.summary.as_str()).collect();
    assert_eq!(kinds, ["click row", "dblclick cell"]);
}

#[test]
fn a_page_in_an_error_loop_cannot_fill_the_trace() {
    let mut trace = Trace::default();
    for n in 0..(MAX_DIAGNOSTICS + 5) {
        trace.push(step("console", &n.to_string()));
    }
    trace.push(step("click", "button"));
    assert_eq!(trace.steps.len(), MAX_DIAGNOSTICS + 1);
    assert_eq!(trace.omitted, 5);
    assert_eq!(trace.len(), MAX_DIAGNOSTICS + 6);
}

#[test]
fn a_long_recording_keeps_how_it_started_and_how_it_ended_and_drops_the_middle() {
    let mut trace = Trace::default();
    for n in 0..(MAX_STEPS + 50) {
        trace.push(step("click", &n.to_string()));
    }
    assert_eq!(trace.steps.len(), MAX_STEPS);
    assert_eq!(trace.omitted, 50);
    assert_eq!(trace.steps[0].summary, "click 0");
    assert_eq!(
        trace.steps.last().unwrap().summary,
        format!("click {}", MAX_STEPS + 49)
    );
    // The first quarter is kept whole; what went came right after it.
    let head = MAX_STEPS / 4;
    assert_eq!(trace.steps[head - 1].summary, format!("click {}", head - 1));
    assert_eq!(trace.steps[head].summary, format!("click {}", head + 50));
}

/// As if time passed: what arrives now no longer settles the last arrival.
fn later(trace: &mut Trace) {
    let started = trace.started.unwrap_or_else(Instant::now);
    trace.started = Some(started - SETTLING - Duration::from_secs(1));
}

#[test]
fn a_redirect_or_a_settling_address_is_the_same_arrival() {
    let mut trace = Trace::default();
    trace.navigated("tab", "https://a.test/", true);
    later(&mut trace);
    // A page's own move, then its redirect and its canonical address.
    let first = trace.navigated("tab", "https://a.test/go", true).unwrap();
    trace.push(first.within("tab"));
    assert!(trace.navigated("tab", "https://b.test/", true).is_none());
    assert!(
        trace
            .navigated("tab", "https://b.test/final", true)
            .is_none()
    );
    assert_eq!(trace.steps.len(), 1);
    assert_eq!(
        trace.steps[0].summary,
        "Page navigated to https://b.test/final"
    );
    assert_eq!(trace.steps[0].details["url"], "https://b.test/final");
    // A human's back that lands, then settles its address.
    later(&mut trace);
    trace.push(Step::new("back", "Went back".into(), []).within("tab"));
    assert!(trace.navigated("tab", "https://a.test/", true).is_none());
    assert!(
        trace
            .navigated("tab", "https://a.test/home", true)
            .is_none()
    );
    assert_eq!(trace.steps[1].details["arrived"], "https://a.test/home");
    // Something the human did in between: the next address is news.
    trace.push(step("click", "Next").within("tab"));
    let next = trace.navigated("tab", "https://a.test/next", true).unwrap();
    trace.push(next);
    // Another tab moving meanwhile is not where this one settled.
    let other = trace.navigated("other", "https://c.test/", true).unwrap();
    assert_eq!(other.summary, "Page navigated to https://c.test/");
    assert_eq!(trace.steps[3].details["url"], "https://a.test/next");
    // Settled: a second later the page moving on by itself is a step of its
    // own, by the browser's word or the page's.
    later(&mut trace);
    let moved = trace
        .navigated("tab", "https://a.test/after", true)
        .unwrap();
    assert_eq!(moved.summary, "Page navigated to https://a.test/after");
    assert_eq!(trace.steps[3].details["url"], "https://a.test/next");
    trace.push(moved);
    later(&mut trace);
    assert!(
        trace
            .navigated("tab", "https://a.test/after#x", false)
            .is_some()
    );
}

/// The window in which an address settles an arrival is the tab's own: a
/// human's step in one tab that just landed is not where another tab went.
#[test]
fn another_tab_moving_does_not_settle_this_ones_arrival() {
    let mut trace = Trace::default();
    trace.navigated("tab", "https://a.test/", true);
    trace.navigated("other", "https://b.test/", true);
    trace.push(Step::new("back", "Went back".into(), []).within("tab"));
    assert!(
        trace
            .navigated("tab", "https://a.test/list", true)
            .is_none()
    );
    assert_eq!(trace.steps[0].details["arrived"], "https://a.test/list");
    let elsewhere = trace
        .navigated("other", "https://b.test/next", true)
        .unwrap();
    assert_eq!(elsewhere.summary, "Page navigated to https://b.test/next");
    assert_eq!(trace.steps[0].details["arrived"], "https://a.test/list");
    // Nor does another tab's page, talking just after this one landed, go
    // unheard for it.
    assert!(
        trace
            .navigated("other", "https://b.test/next#top", false)
            .is_some()
    );
}

#[test]
fn a_load_completes_the_step_that_caused_it_or_is_a_step_of_its_own() {
    let mut trace = Trace::default();
    assert!(trace.navigated("tab", "https://a.test/", true).is_some());
    // The same address again is not news.
    assert!(trace.navigated("tab", "https://a.test/", true).is_none());
    trace.push(Step::new("back", "Went back".into(), []).within("tab"));
    assert!(trace.navigated("tab", "https://b.test/", true).is_none());
    assert_eq!(trace.steps[0].details["arrived"], "https://b.test/");
    // Completed once; the next load, once it has settled, is its own step.
    later(&mut trace);
    let next = trace.navigated("tab", "https://c.test/", true).unwrap();
    assert_eq!(next.summary, "Page navigated to https://c.test/");
    // Tabs are tracked apart.
    assert!(trace.navigated("other", "https://c.test/", true).is_some());
}

#[test]
fn the_page_being_left_cannot_say_where_a_navigation_arrived() {
    let mut trace = Trace::default();
    trace.navigated("tab", "https://a.test/list", true);
    trace.push(Step::new("back", "Went back".into(), []).within("tab"));
    // The old page's last report, flushed as it unloads, at a route of its
    // own: neither a step nor where the back arrived.
    assert!(
        trace
            .navigated("tab", "https://a.test/list#top", false)
            .is_none()
    );
    assert!(trace.steps[0].details.get("arrived").is_none());
    assert_eq!(trace.steps.len(), 1);
    // The browser's own load does.
    assert!(trace.navigated("tab", "https://a.test/", true).is_none());
    assert_eq!(trace.steps[0].details["arrived"], "https://a.test/");
    // The page that was left, still talking just after: neither a step nor
    // where the back arrived, nor where the tab is.
    assert!(
        trace
            .navigated("tab", "https://a.test/list#reviews", false)
            .is_none()
    );
    assert_eq!(trace.steps[0].details["arrived"], "https://a.test/");
    assert_eq!(trace.urls["tab"], "https://a.test/");
    // A route only the page saw, once it has settled, is still a navigation.
    later(&mut trace);
    let moved = trace
        .navigated("tab", "https://a.test/#cart", false)
        .unwrap();
    assert_eq!(moved.summary, "Page navigated to https://a.test/#cart");
    // A page's first report places a tab nobody had placed; it moved nowhere.
    assert!(trace.navigated("fresh", "https://b.test/", false).is_none());
    // And a navigation step in one tab is not completed by another tab.
    trace.push(Step::new("reload", "Reloaded".into(), []).within("tab"));
    trace.navigated("fresh", "https://b.test/next", true);
    assert!(trace.steps.last().unwrap().details.get("arrived").is_none());
}

#[test]
fn two_fields_described_alike_are_two_edits() {
    let mut trace = Trace::default();
    let field = |selector: &str| {
        Step::new(
            "input",
            format!("typed into {selector}"),
            [("target", json!("textbox")), ("selector", json!(selector))],
        )
        .within("tab")
    };
    trace.push(field("input#day"));
    trace.push(field("input#month"));
    trace.push(field("input#month"));
    let said: Vec<_> = trace.steps.iter().map(|s| s.summary.as_str()).collect();
    assert_eq!(said, ["typed into input#day", "typed into input#month"]);
    // The same selector in another frame is another field.
    let mut framed = field("input#month");
    framed.context = Some("frame".into());
    trace.push(framed);
    assert_eq!(trace.steps.len(), 3);
}

#[test]
fn a_step_taken_before_the_load_does_not_hide_where_the_navigation_arrived() {
    let mut trace = Trace::default();
    trace.navigated("tab", "https://a.test/list", true);
    trace.push(Step::new("back", "Went back".into(), []).within("tab"));
    trace.push(Step::new("tab", "Opened a tab".into(), []).within("other"));
    // The new page answers the human before its load is announced.
    assert!(trace.navigated("tab", "https://a.test/", false).is_none());
    trace.push(step("click", "on the new page").within("tab"));
    assert!(trace.navigated("tab", "https://a.test/", true).is_none());
    assert_eq!(trace.steps[0].details["arrived"], "https://a.test/");
    // An address longer than any worth keeping is clipped.
    let long = format!("https://a.test/?{}", "x".repeat(5000));
    let moved = trace.navigated("tab", &long, true).unwrap();
    assert_eq!(
        moved.details["url"].as_str().unwrap().chars().count(),
        URL_MAX
    );
    assert_eq!(
        moved.summary.chars().count(),
        "Page navigated to ".len() + URL_MAX
    );
}

#[test]
fn a_navigation_that_never_arrives_stops_waiting() {
    let back = || {
        let mut trace = Trace::default();
        trace.navigated("tab", "https://a.test/list", true);
        trace.push(Step::new("back", "Went back".into(), []).within("tab"));
        trace
    };
    // While it waits, the page's new address is no step.
    let mut waiting = back();
    assert!(
        waiting
            .navigated("tab", "https://a.test/#cart", false)
            .is_none()
    );
    // Once it has waited long enough it waits no more: the same address is a
    // step of its own, and a later load is not where the back went.
    let mut stale = back();
    stale.started = stale
        .started
        .map(|at| at - (ARRIVAL_WAIT + Duration::from_secs(1)));
    let moved = stale
        .navigated("tab", "https://a.test/#cart", false)
        .expect("a step");
    assert_eq!(moved.summary, "Page navigated to https://a.test/#cart");
    assert!(
        stale
            .navigated("tab", "https://a.test/next", true)
            .is_some()
    );
    assert!(stale.steps[0].details.get("arrived").is_none());
}

#[test]
fn the_human_sees_at_most_fifty_steps_listed_and_the_true_total() {
    let steps: Vec<Step> = (0..60).map(|n| step("click", &n.to_string())).collect();
    let block = activity(steps).prompt_block();
    let (_, summary) = split_activity(&block);
    let summary = summary.unwrap();
    assert_eq!(summary.steps.len(), SUMMARY_STEPS);
    assert_eq!(
        summary.steps[SUMMARY_STEPS - 1],
        format!("click {}", SUMMARY_STEPS - 1)
    );
    assert_eq!(summary.total, 61);
}

#[test]
fn only_a_human_in_control_is_recorded_and_private_mode_leaves_a_gap_marker() {
    let shared = Shared::new(None);
    shared.record(step("click", "ignored"));
    assert!(
        shared.lock().trace.steps.is_empty(),
        "the agent's own input is not a repro"
    );

    // In control, but an agent action that began first is still running.
    shared.lock().human = true;
    shared.record(step("click", "the agent's"));
    assert!(shared.lock().trace.steps.is_empty());
    shared.lock().recording = true;
    shared.record(step("click", "kept"));
    shared.lock().private = true;
    shared.record(step("input", "password"));
    shared.record(step("click", "pay"));
    end_private(&mut shared.lock());
    shared.record(step("click", "after"));
    let said = summaries(&shared);
    assert_eq!(said[0], "click kept");
    assert_eq!(said[1], "Private mode was on: 2 step(s) were not recorded");
    assert_eq!(said[2], "click after");
    assert!(
        !said
            .iter()
            .any(|s| s.contains("password") || s.contains("pay"))
    );
}

#[test]
fn the_agent_is_refused_only_while_a_human_holds_control() {
    let shared = Shared::new(None);
    assert!(shared.refusal().is_none());
    shared.lock().human = true;
    let refusal = shared.refusal().unwrap();
    assert!(refusal.contains("taken control") && refusal.contains("Do not retry"));
}

#[test]
fn restored_steps_go_back_ahead_of_newer_ones() {
    let shared = human();
    shared.record(step("click", "new"));
    shared.restore(Activity {
        omitted: 2,
        ..activity(vec![step("click", "old")])
    });
    assert_eq!(summaries(&shared), ["click old", "click new"]);
    assert_eq!(shared.lock().trace.len(), 4);
    // A takeover's steps are still a takeover's when they come back, though
    // handing them over had cleared the flag.
    let shared = Shared::new(None);
    shared.restore(activity(vec![step("click", "theirs")]));
    assert!(shared.lock().trace.taken);
}

fn report(value: Value) -> String {
    page_step(&value).map(|s| s.summary).unwrap_or_default()
}

#[test]
fn page_reports_read_as_a_person_would_say_them() {
    let at = |kind: &str| json!({ "kind": kind, "target": "button \"Save\"", "selector": "button#save", "x": 10, "y": 20, "top": true, "url": "https://a.test/" });
    assert_eq!(report(at("click")), "Clicked button \"Save\"");
    assert_eq!(report(at("dblclick")), "Double-clicked button \"Save\"");
    assert_eq!(report(at("contextmenu")), "Right-clicked button \"Save\"");
    assert_eq!(
        report(
            json!({ "kind": "input", "target": "textbox \"Code\"", "value": "SAVE20", "top": true })
        ),
        "Typed \"SAVE20\" into textbox \"Code\""
    );
    assert_eq!(
        report(json!({ "kind": "input", "target": "textbox \"Code\"", "value": "", "top": true })),
        "Cleared textbox \"Code\""
    );
    assert_eq!(
        report(
            json!({ "kind": "change", "target": "checkbox \"Agree\"", "checked": true, "top": true })
        ),
        "Checked checkbox \"Agree\""
    );
    assert_eq!(
        report(
            json!({ "kind": "change", "target": "combobox \"Country\"", "value": "Austria", "top": true })
        ),
        "Set combobox \"Country\" to \"Austria\""
    );
    assert_eq!(
        report(json!({ "kind": "key", "key": "Ctrl+K", "top": true })),
        "Pressed Ctrl+K"
    );
    assert_eq!(
        report(json!({ "kind": "scroll", "x": 0, "y": 900, "top": true })),
        "Scrolled the page to (0, 900)"
    );
    assert_eq!(
        report(json!({ "kind": "submit", "target": "form \"Checkout\"", "top": true })),
        "Submitted form \"Checkout\""
    );
    assert_eq!(
        report(
            json!({ "kind": "click", "target": "link \"Pay\"", "top": false, "url": "https://pay.test/frame" })
        ),
        "Clicked link \"Pay\" (in a frame at https://pay.test/frame)"
    );
    assert!(page_step(&json!({ "kind": "mystery", "top": true })).is_none());
}

#[test]
fn a_sensitive_field_reports_its_length_and_never_its_value() {
    let step = page_step(&json!({
        "kind": "input", "target": "password field \"Password\"", "sensitive": true,
        "length": 7, "value": "hunter2", "top": true,
    }))
    .unwrap();
    assert_eq!(
        step.summary,
        "Typed into password field \"Password\" (7 characters, sensitive, not recorded)"
    );
    assert!(step.details.get("value").is_none());
    assert!(!serde_json::to_string(&step).unwrap().contains("hunter2"));
}

fn activity(steps: Vec<Step>) -> Activity {
    Activity {
        agent: "root".into(),
        url: "https://a.test/".into(),
        title: "A".into(),
        viewport: "1280x800".into(),
        steps,
        omitted: 1,
        held: false,
        taken: true,
        started: None,
    }
}

#[test]
fn the_block_round_trips_to_what_the_human_sees_on_their_message() {
    let block = activity(vec![step("click", "a"), step("input", "b")]).prompt_block();
    assert!(block.starts_with(ACTIVITY_OPEN));
    assert!(block.ends_with(ACTIVITY_NOTE));
    assert!(block.contains(ACTIVITY_RETURNED));
    // Sent while the human still drives: the model is told it must wait.
    let held = Activity {
        held: true,
        ..activity(vec![step("click", "a")])
    };
    assert!(held.prompt_block().contains(ACTIVITY_HELD));
    // Marks made while the agent drove claim no takeover.
    let marked = Activity {
        taken: false,
        ..activity(vec![step("mark", "here")])
    };
    let marked = marked.prompt_block();
    assert!(marked.contains(ACTIVITY_MARKED));
    assert!(!marked.contains("took control"), "{marked}");
    let (body, summary) = split_activity(&format!("it breaks here{block}"));
    assert_eq!(body, "it breaks here");
    assert_eq!(
        summary,
        Some(ActivitySummary {
            agent: "root".into(),
            steps: vec!["click a".into(), "input b".into()],
            total: 3,
        })
    );
    // A message the human sent with nothing typed.
    let (body, summary) = split_activity(&block);
    assert_eq!(body, "");
    assert!(summary.is_some());
}

#[test]
fn text_that_merely_mentions_the_tag_is_left_alone() {
    for text in [
        "plain text",
        "see <bruh-browser-activity> in the spec",
        &format!("broken{ACTIVITY_OPEN}not json{ACTIVITY_CLOSE}"),
        &format!("unterminated{ACTIVITY_OPEN}{{}}"),
    ] {
        let (body, summary) = split_activity(text);
        assert_eq!(body, text);
        assert!(summary.is_none());
    }
}

#[test]
fn an_enormous_recording_is_trimmed_from_the_middle_to_fit() {
    let long = "x".repeat(VALUE_MAX);
    let steps: Vec<Step> = (0..MAX_STEPS)
        .map(|n| {
            Step::new(
                "input",
                format!("Typed {n} {long}"),
                [("value", json!(long))],
            )
        })
        .collect();
    let block = activity(steps).prompt_block();
    assert!(block.len() < BLOCK_MAX + 1024, "{}", block.len());
    let (_, summary) = split_activity(&block);
    let summary = summary.unwrap();
    assert_eq!(summary.total, MAX_STEPS + 1, "every step is still counted");
    // From the middle: the first steps and the last survive, the middle goes.
    assert!(summary.steps[0].starts_with("Typed 0 "));
    assert!(summary.steps[1].starts_with("Typed 1 "));
    let json = block
        .split_once(ACTIVITY_OPEN)
        .and_then(|(_, rest)| rest.split_once(ACTIVITY_CLOSE))
        .unwrap()
        .0;
    let kept: Value = serde_json::from_str(json).unwrap();
    let kept: Vec<&str> = kept["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["summary"].as_str().unwrap())
        .collect();
    assert!(
        kept.last()
            .unwrap()
            .starts_with(&format!("Typed {} ", MAX_STEPS - 1))
    );
    let middle = format!("Typed {} ", MAX_STEPS / 2);
    assert!(!kept.iter().any(|s| s.starts_with(&middle)));
}

#[test]
fn dom_keys_become_webdriver_values_or_nothing() {
    assert_eq!(key_value("a").as_deref(), Some("a"));
    assert_eq!(key_value("A").as_deref(), Some("A"));
    assert_eq!(key_value(" ").as_deref(), Some(" "));
    assert_eq!(key_value("é").as_deref(), Some("é"));
    assert_eq!(key_value("Enter").as_deref(), Some("\u{E007}"));
    assert_eq!(key_value("Backspace").as_deref(), Some("\u{E003}"));
    assert_eq!(key_value("ArrowLeft").as_deref(), Some("\u{E012}"));
    assert_eq!(key_value("Control").as_deref(), Some("\u{E009}"));
    assert_eq!(key_value("Meta").as_deref(), Some("\u{E03D}"));
    assert_eq!(key_value("F5").as_deref(), Some("\u{E035}"));
    for none in [
        "Unidentified",
        "Dead",
        "Process",
        "CapsLock",
        "AltGraph",
        "MediaPlay",
    ] {
        assert_eq!(key_value(none), None, "{none}");
    }
}

#[test]
fn input_of_one_kind_goes_in_one_call_and_order_is_kept_across_kinds() {
    let viewport = (1280, 800);
    let mut batch = Batch::default();
    let pointer = |kind, x, y| Input::Pointer {
        kind,
        x,
        y,
        button: 0,
    };
    assert!(
        batch
            .add(&pointer(Pointer::Move, 10.4, 20.6), viewport, "tab")
            .is_none()
    );
    assert!(
        batch
            .add(&pointer(Pointer::Down, 10.0, 20.0), viewport, "tab")
            .is_none()
    );
    assert!(
        batch
            .add(&pointer(Pointer::Up, 5000.0, -3.0), viewport, "tab")
            .is_none()
    );
    let (to, pointers) = batch
        .add(
            &Input::Key {
                down: true,
                key: "Shift".into(),
            },
            viewport,
            "tab",
        )
        .expect("a key flushes the pointer group");
    assert_eq!(to, "tab");
    assert_eq!(pointers[0]["id"], "mouse");
    let actions = pointers[0]["actions"].as_array().unwrap();
    assert_eq!(
        actions[0],
        json!({ "type": "pointerMove", "x": 10, "y": 21 })
    );
    assert_eq!(actions[2], json!({ "type": "pointerDown", "button": 0 }));
    // Clamped into the viewport rather than refused by the browser.
    assert_eq!(
        actions[3],
        json!({ "type": "pointerMove", "x": 1279, "y": 0 })
    );
    assert_eq!(actions[4], json!({ "type": "pointerUp", "button": 0 }));
    // A key a remote page cannot be sent is dropped, not sent as nonsense.
    assert!(
        batch
            .add(
                &Input::Key {
                    down: true,
                    key: "Dead".into()
                },
                viewport,
                "tab"
            )
            .is_none()
    );
    assert_eq!(batch.keys_to(), Some("tab"));
    let (_, keys) = batch
        .add(&Input::Text("x".into()), viewport, "tab")
        .expect("text flushes keys");
    assert_eq!(keys[0]["id"], "keyboard");
    assert_eq!(
        keys[0]["actions"],
        json!([{ "type": "keyDown", "value": "\u{E008}" }])
    );
    assert!(batch.finish().is_none());
    assert_eq!(batch.keys_to(), None);
    batch.add(
        &Input::Wheel {
            x: 1.0,
            y: 2.0,
            delta_x: 0.4,
            delta_y: 120.6,
        },
        viewport,
        "tab",
    );
    let (_, wheel) = batch.finish().unwrap();
    assert_eq!(
        wheel[0]["actions"][0],
        json!({ "type": "scroll", "x": 1, "y": 2, "deltaX": 0, "deltaY": 121 })
    );
}

#[test]
fn input_for_another_browsing_context_goes_in_a_call_of_its_own() {
    let viewport = (1280, 800);
    let mut batch = Batch::default();
    let pointer = |kind, x, y| Input::Pointer {
        kind,
        x,
        y,
        button: 0,
    };
    assert!(
        batch
            .add(&pointer(Pointer::Move, 300.0, 200.0), viewport, "tab")
            .is_none()
    );
    // Over a frame from another site: its own context, its own point.
    let (to, moved) = batch
        .add(&pointer(Pointer::Down, 50.0, 30.0), viewport, "frame")
        .expect("another context flushes the group");
    assert_eq!(to, "tab");
    assert_eq!(
        moved[0]["actions"],
        json!([{ "type": "pointerMove", "x": 300, "y": 200 }])
    );
    batch.add(&pointer(Pointer::Up, 50.0, 30.0), viewport, "frame");
    let (to, clicked) = batch.finish().unwrap();
    assert_eq!(to, "frame");
    assert_eq!(clicked[0]["actions"].as_array().unwrap().len(), 4);
}

#[test]
fn a_press_in_a_frame_holds_its_drag_inside_the_frame() {
    let captured = Captured {
        tab: "tab".into(),
        context: "frame".into(),
        dx: 100,
        dy: 100,
        size: Some((400, 200)),
        buttons: vec![0],
    };
    assert_eq!(captured.place(150, 130), (50, 30));
    // Dragged out of it, held at its edge rather than refused.
    assert_eq!(captured.place(20, 900), (0, 199));
    assert_eq!(captured.place(5000, 120), (399, 20));
    let unmeasured = Captured {
        size: None,
        ..captured
    };
    assert_eq!(unmeasured.place(20, 900), (0, 800));
}

#[test]
fn a_jpeg_says_how_big_it_is() {
    // SOI, an APP0 segment, then a baseline SOF0 with height 800, width 1280.
    let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
    jpeg.extend([0xFF, 0xC0, 0x00, 0x11, 0x08, 0x03, 0x20, 0x05, 0x00]);
    assert_eq!(jpeg_size(&jpeg), Some((1280, 800)));
    assert_eq!(jpeg_size(b"\x89PNG"), None);
    assert_eq!(jpeg_size(&[0xFF, 0xD8, 0xFF]), None);
}

#[test]
fn a_catalog_lists_live_browsers_in_registration_order_and_forgets_dropped_ones() {
    let catalog = BrowserCatalog::new();
    let mut changes = catalog.changes();
    let root = Arc::new(Browser::at("/nonexistent/firefox".into()).with_catalog(catalog.clone()));
    catalog.register("root", &root);
    let child = root.fork_for_agent("helper").unwrap();
    let grandchild = child.fork_for_agent("deep").unwrap();
    assert!(changes.has_changed().unwrap());
    let names: Vec<String> = catalog
        .browsers()
        .iter()
        .map(|b| b.agent().to_string())
        .collect();
    assert_eq!(names, ["root", "helper", "deep"]);
    // Two creates of one name both fork before either is admitted; the loser
    // drops its fork, and the name is the installed agent's browser again.
    let loser = root.fork_for_agent("helper").unwrap();
    let names: Vec<String> = catalog
        .browsers()
        .iter()
        .map(|b| b.agent().to_string())
        .collect();
    assert_eq!(names, ["root", "helper", "deep"], "listed once");
    drop(loser);
    let helper = catalog.get("helper").expect("the installed helper");
    assert!(std::ptr::addr_eq(
        Arc::as_ptr(&helper.browser),
        Arc::as_ptr(&child)
    ));
    // A recreated agent's browser stands for the name.
    let again = root.fork_for_agent("helper").unwrap();
    let newest = catalog.get("helper").unwrap();
    assert!(std::ptr::addr_eq(
        Arc::as_ptr(&newest.browser),
        Arc::as_ptr(&again)
    ));
    drop((helper, newest));
    changes.mark_unchanged();
    drop(child);
    drop(grandchild);
    assert!(
        changes.has_changed().unwrap(),
        "dropping a browser is a change"
    );
    let names: Vec<String> = catalog
        .browsers()
        .iter()
        .map(|b| b.agent().to_string())
        .collect();
    assert_eq!(names, ["root", "helper"]);
    assert!(catalog.get("deep").is_none());
    drop(again);
    assert!(catalog.get("helper").is_none());
}

/// A "Firefox" that only leaves a mark that something tried to start it.
fn unlaunchable(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let binary = dir.join("firefox");
    let marker = dir.join("launched");
    std::fs::write(
        &binary,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    (binary, marker)
}

#[tokio::test]
async fn a_browser_nobody_started_reports_itself_without_starting() {
    let dir = tempfile::tempdir().unwrap();
    let (binary, launched) = unlaunchable(dir.path());
    let catalog = BrowserCatalog::new();
    let root = Arc::new(
        Browser::at(binary)
            .with_profile(dir.path().join("profile"))
            .with_viewport(1024, 700)
            .with_catalog(catalog.clone()),
    );
    catalog.register("root", &root);
    let live = catalog.get("root").unwrap();
    let status = live.status().await;
    assert_eq!(
        status,
        Status {
            agent: "root".into(),
            running: false,
            headless: root.config.headless,
            viewport: (1024, 700),
            tabs: vec![],
            active_tab: None,
            human: false,
            private_mode: false,
            recorded_steps: 0,
            webrtc: false,
        }
    );
    assert!(live.frame(None, 80, None).await.is_err());
    assert!(live.start_stream(None).await.is_err());
    assert!(
        live.input(None, vec![Input::Back])
            .await
            .unwrap_err()
            .to_string()
            .contains("take control")
    );
    assert!(live.set_private(true).is_err());
    assert!(live.answer_stream("never", "v=0").await.is_err());
    assert!(live.stop_stream("never").await.is_ok());
    assert!(catalog.take_activity("root").await.is_none());
    assert!(!live.is_running().await);
    assert!(!launched.exists(), "watching tried to start Firefox");
    // Opening it is what starts one.
    assert!(live.open().await.is_err());
    assert!(launched.exists());
    // A takeover that cannot start one takes nothing over: not control, and
    // not the claim that the human drove, which later marks would inherit.
    assert!(live.take_control().await.is_err());
    let state = root.shared.lock();
    assert!(!state.human && !state.recording);
    assert!(!state.trace.taken);
    assert!(state.trace.started.is_none());
}

#[test]
fn the_address_a_viewer_reached_comes_first_and_nothing_else_changes() {
    let offer = "v=0\r\n\
a=candidate:0 1 UDP 2121859327 192.168.1.22 56065 typ host\r\n\
a=candidate:3 1 UDP 2121007359 100.64.0.10 47005 typ host\r\n\
a=candidate:23 1 TCP 2104262911 100.64.0.10 63257 typ host tcptype passive\r\n\
a=candidate:3 2 UDP 2121007358 100.64.0.10 43278 typ host\r\n\
a=candidate:5 1 UDP 2122055935 172.17.0.1 50232 typ host\r\n\
a=rtpmap:120 VP8/90000\r\n";
    let preferred = offer_preferring(offer, "100.64.0.10".parse().unwrap());
    let lines: Vec<&str> = preferred.split("\r\n").collect();
    assert_eq!(lines.len(), offer.split("\r\n").count());
    assert_eq!(
        lines[1],
        "a=candidate:0 1 UDP 2121859327 192.168.1.22 56065 typ host"
    );
    assert_eq!(
        lines[2],
        "a=candidate:3 1 UDP 2130706431 100.64.0.10 47005 typ host"
    );
    // TCP keeps its place behind UDP; the second component its own priority.
    assert_eq!(
        lines[3],
        "a=candidate:23 1 TCP 2104262911 100.64.0.10 63257 typ host tcptype passive"
    );
    assert_eq!(
        lines[4],
        "a=candidate:3 2 UDP 2130706430 100.64.0.10 43278 typ host"
    );
    assert!(preferred.ends_with("a=rtpmap:120 VP8/90000\r\n"));
    // An address Firefox does not offer (loopback, a proxy elsewhere): as it was.
    assert_eq!(offer_preferring(offer, "127.0.0.1".parse().unwrap()), offer);
}

#[test]
fn a_site_is_near_enough_its_registrable_domain() {
    assert_eq!(
        host_of("https://User@API.Example.com:8443/x?y#z").as_deref(),
        Some("api.example.com")
    );
    assert_eq!(host_of("http://[::1]:7777/").as_deref(), Some("::1"));
    assert_eq!(host_of("about:blank"), None);
    for (host, site) in [
        ("api.example.com", "example.com"),
        ("example.com", "example.com"),
        ("www.bbc.co.uk", "bbc.co.uk"),
        ("bbc.co.uk", "bbc.co.uk"),
        ("shop.example.com.au", "example.com.au"),
        ("api.fly.io", "fly.io"),
        ("298279967.log.optimizely.com", "optimizely.com"),
        ("the-internet.herokuapp.com", "herokuapp.com"),
        ("localhost", "localhost"),
        ("100.64.0.10", "100.64.0.10"),
    ] {
        assert_eq!(site_of(host), site, "{host}");
    }
}

#[test]
fn diagnostics_from_other_sites_are_counted_together_by_host() {
    let shared = Shared::new(None);
    // Nothing placed yet: nothing can be told apart.
    assert_eq!(shared.elsewhere("https://tracker.test/x"), None);
    shared
        .lock()
        .trace
        .place("tab", "https://app.example.com/cart");
    assert_eq!(shared.elsewhere("https://api.example.com/v1/cart"), None);
    assert_eq!(
        shared
            .elsewhere("https://1.log.optimizely.com/event")
            .as_deref(),
        Some("1.log.optimizely.com")
    );
    assert_eq!(shared.elsewhere("not a url"), None);
    let error = |text: &str, thrown: Option<&str>| {
        json!({ "level": "error", "text": text,
            "stackTrace": { "callFrames": thrown.map(|url| vec![json!({ "url": url })]).unwrap_or_default() } })
    };
    let from = |text: &str, thrown: Option<&str>| shared.console_elsewhere(&error(text, thrown));
    assert_eq!(
        from(
            "TypeError: cart is undefined",
            Some("https://app.example.com/app.js")
        ),
        None
    );
    assert_eq!(from("Uncaught SyntaxError", None), None);
    assert_eq!(
        from("TypeError: x", Some("https://ads.adnetwork.test/ad.js")).as_deref(),
        Some("ads.adnetwork.test")
    );
    // The first address named, whatever its scheme.
    assert_eq!(
        from(
            "Blocked https://api.example.com/v1 (see http://docs.vendor.test/cors)",
            None
        ),
        None
    );
    assert_eq!(
        from(
            "Blocked https://cdn.vendor.test/x (see http://api.example.com/)",
            None
        )
        .as_deref(),
        Some("cdn.vendor.test")
    );
    assert!(cookie_refused(Some(
        "Cookie \u{201c}optimizelySegments\u{201d} has been rejected for invalid domain."
    )));
    assert!(!cookie_refused(Some("TypeError: Cookie is undefined")));

    // Not while nobody records: the agent's own noise is no handback.
    shared.record_elsewhere("1.log.optimizely.com", "GET x (refused)");
    assert!(shared.lock().trace.steps.is_empty());
    assert!(!shared.lock().trace.taken);
    // Counted in one step, by host, told after what came before its latest.
    shared.lock().recording = true;
    shared.record_elsewhere("1.log.optimizely.com", "GET x (refused)");
    shared.record(step("click", "Pay"));
    shared.record_elsewhere("1.log.optimizely.com", "GET x (refused)");
    shared.record_elsewhere("api.company.test", "GET x (refused)");
    let said = summaries(&shared);
    assert_eq!(said.len(), 2, "{said:?}");
    assert_eq!(said[0], "click Pay");
    assert_eq!(
        said[1],
        "Requests or scripts on other sites failed: 1.log.optimizely.com \u{d7}2, api.company.test \u{d7}1"
    );
    // Ten hosts are not ten names.
    for n in 0..12 {
        shared.record_elsewhere(&format!("h{n}.test"), "GET x (refused)");
    }
    let state = shared.lock();
    let sites = state.trace.steps[1].details["sites"].as_object().unwrap();
    assert_eq!(sites.len(), ELSEWHERE_HOSTS + 1);
    assert_eq!(sites["other hosts"], 6);
    let first = state.trace.steps[1].details["first"].as_object().unwrap();
    assert_eq!(first.len(), ELSEWHERE_HOSTS, "{first:?}");
    assert!(!first.contains_key("other hosts"));
    // Most failures first, the hosts not named last.
    let summary = &state.trace.steps[1].summary;
    assert!(
        summary.contains("failed: 1.log.optimizely.com \u{d7}2, "),
        "{summary}"
    );
    assert!(summary.ends_with(", other hosts \u{d7}6"), "{summary}");
    let before = state.trace.steps[1].clone();
    drop(state);
    // Not in private mode: nothing about it changes.
    shared.lock().private = true;
    shared.record_elsewhere("api.company.test", "GET x (refused)");
    assert_eq!(shared.lock().trace.steps[1], before);
    assert_eq!(shared.lock().unrecorded, 0);
}

#[test]
fn what_fails_as_a_page_lands_does_not_come_between_it_and_its_settling() {
    let mut trace = Trace::default();
    trace.navigated("tab", "https://a.test/", true);
    later(&mut trace);
    trace.push(Step::new("back", "Went back".into(), []).within("tab"));
    assert!(
        trace
            .navigated("tab", "https://a.test/list", true)
            .is_none()
    );
    // A tracker fails, and the page reports a console error, as it lands.
    trace.push(Step::new("elsewhere", "other sites".into(), []));
    trace.push(Step::new("console", "Console error: x".into(), []).within("tab"));
    // The page settles its address: still the same arrival.
    assert!(
        trace
            .navigated("tab", "https://a.test/list?p=1", true)
            .is_none()
    );
    assert_eq!(trace.steps[0].details["arrived"], "https://a.test/list?p=1");
    // The page that was left, still talking: still nothing.
    assert!(
        trace
            .navigated("tab", "https://a.test/old", false)
            .is_none()
    );
    // An anchor the page jumped to as it landed is not the human scrolling.
    trace.push(step("scroll", "page").within("tab"));
    assert!(trace.steps.iter().all(|s| s.kind != "scroll"));
    // Typing in bursts, an autocomplete failing between: one edit.
    trace.push(step("input", "Search").within("tab"));
    trace.push(Step::new("network", "Request failed".into(), []).within("tab"));
    trace.push(step("input", "Search").within("tab"));
    assert_eq!(trace.steps.iter().filter(|s| s.kind == "input").count(), 1);
}

#[test]
fn firefoxs_own_error_page_says_the_navigation_failed() {
    let mut trace = Trace::default();
    trace.navigated("tab", "https://a.test/", true);
    later(&mut trace);
    trace.push(
        Step::new(
            "navigate",
            "Opened".into(),
            [("url", json!("https://down.test/"))],
        )
        .within("tab"),
    );
    let page = "about:neterror?e=connectionFailure&u=https%3A//down.test/&c=UTF-8&d=Firefox%20can%E2%80%99t";
    assert!(trace.navigated("tab", page, true).is_none());
    assert_eq!(trace.steps.len(), 1, "no step for the error page");
    assert_eq!(
        trace.steps[0].details["failed"],
        "the page did not load (connectionFailure)"
    );
    assert!(trace.steps[0].details.get("arrived").is_none());
    assert_eq!(
        error_page("about:certerror?e=nssBadCert&u=x").as_deref(),
        Some("the page did not load (nssBadCert)")
    );
    assert_eq!(
        error_page("about:neterror").as_deref(),
        Some("the page did not load")
    );
    assert_eq!(error_page("https://a.test/about:neterror"), None);
}

#[test]
fn steps_put_back_count_against_the_diagnostics_allowance_again() {
    let shared = Shared::new(None);
    shared.lock().recording = true;
    for n in 0..MAX_DIAGNOSTICS {
        shared.record(Step::new("console", format!("Console error: {n}"), []));
    }
    let taken = {
        let mut state = shared.lock();
        let steps = std::mem::take(&mut state.trace.steps);
        state.trace.diagnostics = 0;
        Activity {
            steps,
            omitted: 0,
            ..activity(vec![])
        }
    };
    shared.restore(taken);
    shared.record(Step::new(
        "console",
        "Console error: one too many".into(),
        [],
    ));
    let state = shared.lock();
    assert_eq!(state.trace.steps.len(), MAX_DIAGNOSTICS);
    assert_eq!(state.trace.omitted, 1);
}

#[test]
fn an_ipv4_mapped_address_finds_the_ipv4_candidate() {
    let offer = "a=candidate:3 1 UDP 2121007359 100.64.0.10 47005 typ host\r\n";
    let mapped: std::net::IpAddr = "::ffff:100.64.0.10".parse().unwrap();
    assert_eq!(
        offer_preferring(offer, mapped),
        "a=candidate:3 1 UDP 2130706431 100.64.0.10 47005 typ host\r\n"
    );
}

#[test]
fn a_double_click_and_an_edit_are_one_step_whatever_failed_between() {
    let shared = Shared::new(None);
    shared.lock().recording = true;
    shared.lock().trace.place("tab", "https://app.example.com/");
    // A tracker fails on each click; the double click still replaces both.
    shared.record(step("click", "Row 3"));
    shared.record_elsewhere(
        "log.tracker.test",
        "GET https://log.tracker.test/e (refused)",
    );
    shared.record(step("click", "Row 3"));
    shared.record_elsewhere(
        "log.tracker.test",
        "POST https://log.tracker.test/later (refused)",
    );
    shared.record(step("dblclick", "Row 3"));
    assert_eq!(
        shared
            .lock()
            .trace
            .steps
            .iter()
            .map(|s| s.kind.as_str())
            .collect::<Vec<_>>(),
        ["elsewhere", "dblclick"]
    );
    // Typing in bursts with a failure between: one edit, told after it, so
    // the steps stay oldest first.
    shared.record(step("input", "Search"));
    shared.record(Step::new(
        "network",
        "Request failed: GET /suggest".into(),
        [],
    ));
    shared.record(step("input", "Search"));
    let state = shared.lock();
    let kinds: Vec<&str> = state.trace.steps.iter().map(|s| s.kind.as_str()).collect();
    assert_eq!(kinds, ["elsewhere", "dblclick", "network", "input"]);
    let times: Vec<u64> = state.trace.steps.iter().map(|s| s.t).collect();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "{times:?}");
    // The first thing a host said is kept: a site's own script on an asset
    // domain still says what broke. Only named hosts keep one.
    assert_eq!(
        state.trace.steps[0].details["first"]["log.tracker.test"],
        "GET https://log.tracker.test/e (refused)"
    );
}

#[test]
fn a_page_that_would_not_load_is_told_past_the_diagnostics_allowance() {
    let shared = Shared::new(None);
    shared.lock().recording = true;
    for n in 0..MAX_DIAGNOSTICS + 3 {
        shared.record(Step::new("console", format!("Console error: {n}"), []));
    }
    shared.record(Step::new(
        "load_failed",
        "Could not load https://down.test/ (NS_ERROR_UNKNOWN_HOST)".into(),
        [],
    ));
    let said = summaries(&shared);
    assert_eq!(
        said.last().unwrap(),
        "Could not load https://down.test/ (NS_ERROR_UNKNOWN_HOST)"
    );
    assert_eq!(said.len(), MAX_DIAGNOSTICS + 1);
}

/// Firefox's offer as a viewer gets it: AV1, VP8, VP9 in that order, each
/// with its repair stream after it, then redundancy; no H.264 and nothing
/// about a codec that is not offered (Chrome refuses such an offer).
#[test]
fn a_viewer_is_offered_the_codecs_that_look_best_and_nothing_it_cannot_use() {
    let offer = [
        "v=0",
        "m=audio 9 UDP/TLS/RTP/SAVPF 109",
        "a=rtpmap:109 opus/48000/2",
        "m=video 9 UDP/TLS/RTP/SAVPF 120 124 121 125 126 127 105 106 99 100 123 122 119",
        "a=fmtp:126 profile-level-id=42e01f;level-asymmetry-allowed=1;packetization-mode=1",
        "a=fmtp:124 apt=120",
        "a=fmtp:125 apt=121",
        "a=fmtp:127 apt=126",
        "a=fmtp:106 apt=105",
        "a=fmtp:100 apt=99",
        "a=fmtp:119 apt=122",
        "a=rtcp-fb:120 nack",
        "a=rtcp-fb:126 nack",
        "a=rtcp-fb:97 transport-cc",
        "a=rtcp-fb:99 nack pli",
        "a=rtcp-fb:* ccm fir",
        "a=rtpmap:120 VP8/90000",
        "a=rtpmap:124 rtx/90000",
        "a=rtpmap:121 VP9/90000",
        "a=rtpmap:125 rtx/90000",
        "a=rtpmap:126 H264/90000",
        "a=rtpmap:127 rtx/90000",
        "a=rtpmap:105 H264/90000",
        "a=rtpmap:106 rtx/90000",
        "a=rtpmap:99 AV1/90000",
        "a=rtpmap:100 rtx/90000",
        "a=rtpmap:123 ulpfec/90000",
        "a=rtpmap:122 red/90000",
        "a=rtpmap:119 rtx/90000",
        "a=ssrc:1 cname:x",
        "",
    ]
    .join("\r\n");
    let offered = offer_codecs(&offer);
    let lines: Vec<&str> = offered.split("\r\n").collect();
    assert!(
        offered.contains("\r\nm=video 9 UDP/TLS/RTP/SAVPF 99 100 120 124 121 125 123 122 119\r\n"),
        "{offered}"
    );
    for gone in ["126", "127", "105", "106", "97"] {
        assert!(
            !lines
                .iter()
                .any(|l| l.starts_with("a=") && l.contains(&format!(":{gone} "))),
            "{gone} is still described: {offered}"
        );
    }
    // What concerns every codec, the other media and the rest stay.
    for stays in [
        "a=rtcp-fb:* ccm fir",
        "a=rtpmap:109 opus/48000/2",
        "a=fmtp:100 apt=99",
        "a=rtcp-fb:99 nack pli",
        "a=ssrc:1 cname:x",
    ] {
        assert!(lines.contains(&stays), "{stays}: {offered}");
    }
    assert!(offered.ends_with("\r\n"));
    // Nothing to choose between: as it came.
    let other = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 126\r\na=rtpmap:126 H264/90000\r\n";
    assert_eq!(offer_codecs(other), other);
    assert_eq!(offer_codecs("v=0\r\n"), "v=0\r\n");
}

/// The Lufthansa expiry date: a page a bar shrank from 800 to 743 pixels,
/// shown to the human as it is. The field's middle at y=503 in what they
/// see is y=542 in the viewport they were told, the help text's place; moved
/// back onto the page it is the field again.
#[test]
fn a_point_in_the_viewport_told_moves_onto_the_page_as_it_is() {
    let click = |x: f64, y: f64| Input::Pointer {
        kind: Pointer::Down,
        x,
        y,
        button: 0,
    };
    let Input::Pointer { x, y, .. } = onto_page(click(327.0, 542.0), (1280, 800), (1280, 743))
    else {
        panic!("not a pointer");
    };
    assert_eq!((x.round(), y.round()), (327.0, 503.0));
    // A wheel turn moves the page as far as the human dragged it in the picture.
    assert_eq!(
        onto_page(
            Input::Wheel {
                x: 640.0,
                y: 400.0,
                delta_x: 0.0,
                delta_y: 100.0
            },
            (1280, 800),
            (640, 400),
        ),
        Input::Wheel {
            x: 320.0,
            y: 200.0,
            delta_x: 0.0,
            delta_y: 50.0
        }
    );
    // The same size, or anything without a point, is left alone.
    assert_eq!(
        onto_page(click(1.5, 2.5), (1280, 800), (1280, 800)),
        click(1.5, 2.5)
    );
    let key = Input::Key {
        down: true,
        key: "a".into(),
    };
    assert_eq!(onto_page(key.clone(), (1280, 800), (1280, 743)), key);
}
