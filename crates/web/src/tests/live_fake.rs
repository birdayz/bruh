#![cfg(unix)]
//! The live browser pane's success paths (RFC 0026) through the whole HTTP
//! stack, against `bruh_browser::testing`'s fake Firefox: a running browser
//! on `Watch` and how it is kept current, frames as bytes, streams, control,
//! input and its limits, and the human's steps riding along with their next
//! message. `browser.rs` covers refusals without a browser, the input mapping
//! and the handback of seeded steps. Its ignored test checks takeover, input,
//! frames and the handback against a real Firefox; streams, marks, private
//! mode and tabs over these RPCs have run only against the fake.
use super::*;
use crate::proto::bruh::web::v1 as pb;
use bruh_browser::testing::{self, FakeFirefox};

/// A server whose conversations' browsers launch the fake. The fixture's
/// directory is every conversation's working directory, so the base profile
/// (`browser-profile`) is in it, and the fake listens for that.
async fn serving(steps: Value) -> (tempfile::TempDir, Arc<Server>, FakeFirefox) {
    let (dir, server, _) =
        fixture_browsing(steps, false, None, Some(testing::binary().to_path_buf()));
    let fake = FakeFirefox::serve(dir.path()).await;
    fake.set_page("tab-1", "https://shop.test/", "Shop");
    (dir, server, fake)
}

/// The root's browser on a `Watch` message, if it carries the list.
fn root(v: &Value) -> &Value {
    &v["browsers"]["browsers"][0]
}

#[tokio::test]
async fn an_open_browser_is_watched_running_and_framed_until_firefox_goes() {
    let (dir, server, fake) = serving(json!([])).await;
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;

    ok(&server, "OpenBrowser", about(&id, json!({}))).await;
    let seen = until(&mut tab, |v| {
        root(v)["running"] == true && root(v)["tabs"][0]["title"] == "Shop"
    })
    .await;
    let status = root(seen.last().unwrap());
    assert_eq!(
        status["tabs"],
        json!([{ "id": "tab-1", "url": "https://shop.test/", "title": "Shop" }])
    );
    assert_eq!(status["activeTab"], "tab-1");
    assert_eq!(status["webrtc"], true, "{status}");
    assert_eq!(status["headless"], true, "{status}");
    let launches = fake.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(fake.system_access_launches(), [true]);

    let response = frame(&server, &format!("conversation={id}&quality=60")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers["content-type"], "image/jpeg");
    let (w, h) = testing::JPEG_SIZE;
    assert_eq!(headers["x-bruh-frame-width"], w.to_string().as_str());
    assert_eq!(headers["x-bruh-frame-height"], h.to_string().as_str());
    let etag = headers["etag"].to_str().unwrap().to_string();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (w, h));
    let asked = fake
        .params_of("browsingContext.captureScreenshot")
        .pop()
        .unwrap();
    assert_eq!(
        asked["format"],
        json!({ "type": "image/jpeg", "quality": 0.6 })
    );
    assert_eq!(asked["context"], "tab-1");

    // The same pixels again cost nothing.
    let response = frame(
        &server,
        &format!("conversation={id}&quality=60&since={etag}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // A capture that fails while Firefox runs is an error to show, not "not running".
    fake.fail("browsingContext.captureScreenshot", true);
    let response = frame(&server, &format!("conversation={id}")).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    fake.fail("browsingContext.captureScreenshot", false);
    // Frames are the pane's, not screenshots for a human to open later.
    let shots = std::fs::read_dir(dir.path().join("browser-shots"))
        .map(|dir| dir.count())
        .unwrap_or(0);
    assert_eq!(shots, 0, "a viewer frame was written to disk");

    // Firefox goes away: the pane hears so, and frames say nothing runs.
    fake.hang_up();
    until(&mut tab, |v| {
        v["browsers"]["browsers"]
            .as_array()
            .is_some_and(|list| list[0].get("running").is_none())
    })
    .await;
    let response = frame(&server, &format!("conversation={id}")).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    server.close().await;
}

#[tokio::test]
async fn frames_over_rpc_answer_as_the_route_does() {
    let (_dir, server, fake) = serving(json!([])).await;
    let id = create(&server).await;
    ok(&server, "OpenBrowser", about(&id, json!({}))).await;
    let ask = |since: &str| pb::GetBrowserFrameRequest {
        conversation_id: id.clone(),
        quality: Some(60),
        since: since.into(),
        ..Default::default()
    };

    let frame = rpc_frame(&server, ask("")).await.unwrap();
    assert!(!frame.unchanged);
    assert_eq!((frame.width, frame.height), testing::JPEG_SIZE);
    let decoded =
        image::load_from_memory_with_format(&frame.jpeg, image::ImageFormat::Jpeg).unwrap();
    assert_eq!((decoded.width(), decoded.height()), testing::JPEG_SIZE);
    assert!(!frame.etag.is_empty());

    // The same pixels again: no picture.
    let same = rpc_frame(&server, ask(&frame.etag)).await.unwrap();
    assert!(same.unchanged && same.jpeg.is_empty() && same.etag.is_empty());

    // A capture that fails is not "nothing runs".
    fake.fail("browsingContext.captureScreenshot", true);
    assert_eq!(
        rpc_frame(&server, ask("")).await.unwrap_err(),
        "unavailable"
    );
    fake.fail("browsingContext.captureScreenshot", false);

    fake.hang_up();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match rpc_frame(&server, ask("")).await {
            Err(code) if code == "failed_precondition" => break,
            other => assert!(
                tokio::time::Instant::now() < deadline,
                "still framed after Firefox went: {other:?}"
            ),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.close().await;
}

#[tokio::test]
async fn a_stream_is_started_answered_switched_and_stopped() {
    let (_dir, server, fake) = serving(json!([])).await;
    let id = create(&server).await;
    ok(&server, "OpenBrowser", about(&id, json!({}))).await;

    let started = ok(&server, "StartBrowserStream", about(&id, json!({}))).await;
    let stream = started["streamId"].as_str().unwrap().to_string();
    assert_eq!(started["offerSdp"], testing::OFFER);
    let quoted = serde_json::to_string(&stream).unwrap();

    let answer = "v=0\r\no=- 2 2 IN IP4 127.0.0.1\r\n";
    ok(
        &server,
        "AnswerBrowserStream",
        about(&id, json!({ "streamId": stream, "answerSdp": answer })),
    )
    .await;
    ok(
        &server,
        "SwitchBrowserStream",
        about(&id, json!({ "streamId": stream, "tab": "tab-1" })),
    )
    .await;
    ok(
        &server,
        "StopBrowserStream",
        about(&id, json!({ "streamId": stream })),
    )
    .await;
    let calls: Vec<String> = fake
        .evaluated_in(testing::CHROME)
        .into_iter()
        .filter(|e| e.starts_with("window.__bruhLive."))
        .collect();
    assert_eq!(
        calls,
        [
            format!("window.__bruhLive.start({quoted}, \"tab-1\", 1280, 800)"),
            format!(
                "window.__bruhLive.answer({quoted}, {})",
                serde_json::to_string(answer).unwrap()
            ),
            format!("window.__bruhLive.show({quoted}, \"tab-1\", 1280, 800)"),
            format!("window.__bruhLive.stop({quoted})"),
        ]
    );
    // A stopped stream is not answered.
    assert_eq!(
        rpc(
            &server,
            "AnswerBrowserStream",
            about(&id, json!({ "streamId": stream, "answerSdp": answer })),
        )
        .await
        .unwrap_err(),
        "failed_precondition"
    );
    server.close().await;
}

#[tokio::test]
async fn a_takeover_is_driven_marked_and_handed_back_with_the_next_message() {
    let (dir, server, fake) = serving(json!([{ "text": "I see what you did" }])).await;
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    let control = |action: &str| about(&id, json!({ "action": action }));

    ok(
        &server,
        "ControlBrowser",
        control("BROWSER_CONTROL_ACTION_TAKE"),
    )
    .await;
    until(&mut tab, |v| {
        root(v)["control"] == "BROWSER_CONTROL_HUMAN" && root(v)["running"] == true
    })
    .await;

    ok(
        &server,
        "ControlBrowser",
        control("BROWSER_CONTROL_ACTION_PRIVATE_ON"),
    )
    .await;
    until(&mut tab, |v| root(v)["privateMode"] == true).await;
    ok(
        &server,
        "ControlBrowser",
        control("BROWSER_CONTROL_ACTION_PRIVATE_OFF"),
    )
    .await;
    // Leaving private mode leaves a gap marker: the first step.
    until(&mut tab, |v| {
        root(v).get("privateMode").is_none() && root(v)["recordedSteps"] == 1
    })
    .await;

    ok(
        &server,
        "ControlBrowser",
        about(
            &id,
            json!({ "action": "BROWSER_CONTROL_ACTION_MARK", "note": "look here" }),
        ),
    )
    .await;
    until(&mut tab, |v| root(v)["recordedSteps"] == 2).await;
    let shots: Vec<_> = std::fs::read_dir(dir.path().join("browser-shots"))
        .unwrap()
        .collect();
    assert_eq!(shots.len(), 1, "the mark's screenshot");

    // Pointer input comes in binary, as the pane sends it.
    binary_input(&server, click(&id, 200.4, 129.6))
        .await
        .unwrap();
    let performed = fake.params_of("input.performActions").pop().unwrap();
    assert_eq!(performed["context"], "tab-1");
    assert_eq!(
        performed["actions"][0]["actions"],
        json!([
            { "type": "pointerMove", "x": 200, "y": 130 },
            { "type": "pointerDown", "button": 0 },
            { "type": "pointerMove", "x": 200, "y": 130 },
            { "type": "pointerUp", "button": 0 },
        ])
    );
    // What the click did is the page's to say.
    fake.report(
        "tab-1",
        json!({
            "kind": "click", "top": true, "url": "https://shop.test/",
            "target": "button \"Apply coupon\"",
        }),
    );
    until(&mut tab, |v| root(v)["recordedSteps"] == 3).await;
    ok(
        &server,
        "BrowserInput",
        about(&id, json!({ "events": [{ "navigate": "shop.test/next" }] })),
    )
    .await;
    assert_eq!(
        fake.params_of("browsingContext.navigate"),
        [json!({ "context": "tab-1", "url": "https://shop.test/next", "wait": "none" })]
    );
    until(&mut tab, |v| root(v)["recordedSteps"] == 4).await;

    // Tabs, as the pane's tab strip asks for them.
    let input = |event: Value| about(&id, json!({ "events": [event] }));
    ok(
        &server,
        "BrowserInput",
        input(json!({ "newTab": { "url": "example.test" } })),
    )
    .await;
    assert_eq!(fake.tabs(), ["tab-1", "tab-2"]);
    until(&mut tab, |v| root(v)["activeTab"] == "tab-2").await;
    ok(
        &server,
        "BrowserInput",
        input(json!({ "selectTab": "tab-1" })),
    )
    .await;
    until(&mut tab, |v| root(v)["activeTab"] == "tab-1").await;
    ok(
        &server,
        "BrowserInput",
        input(json!({ "closeTab": "tab-2" })),
    )
    .await;
    assert_eq!(fake.tabs(), ["tab-1"]);
    until(&mut tab, |v| root(v)["recordedSteps"] == 7).await;

    ok(
        &server,
        "ControlBrowser",
        control("BROWSER_CONTROL_ACTION_RELEASE"),
    )
    .await;
    until(&mut tab, |v| root(v)["control"] == "BROWSER_CONTROL_AGENT").await;
    assert_eq!(fake.count("input.releaseActions"), 1);

    // A message refused goes nowhere; the steps wait, still a takeover's.
    assert_eq!(
        rpc(
            &server,
            "Send",
            about(&id, json!({ "text": "x", "attachmentIds": ["not-an-id"] })),
        )
        .await
        .unwrap_err(),
        "invalid_argument"
    );
    // Nothing typed: the activity is the message.
    ok(&server, "Send", about(&id, json!({ "text": "" }))).await;
    // Taking the steps is published apart from the turn, before or after it
    // ends: look for both in everything read.
    let drained = |v: &Value| v.get("browsers").is_some() && root(v).get("recordedSteps").is_none();
    let mut seen = until(&mut tab, turn_ended("root")).await;
    if !seen.iter().any(drained) {
        seen.extend(until(&mut tab, drained).await);
    }
    let message = entries(&seen, "root")
        .into_iter()
        .find(|e| e["message"]["role"] == "ROLE_USER")
        .expect("the human's message")
        .clone();
    let activity = &message["message"]["browserActivity"];
    assert_eq!(
        activity["steps"],
        json!([
            "Private mode was on for a while; nothing from it was recorded",
            "Marked this moment: look here",
            "Clicked button \"Apply coupon\"",
            "Opened https://shop.test/next from the address bar",
            "Opened a new tab at https://example.test",
            "Switched to the tab at https://shop.test/next",
            "Closed a tab",
        ]),
        "{message}"
    );
    let told = journal(&dir);
    assert!(
        told.contains("took control of your browser and did the above. They have handed it back"),
        "the model was not told the human drove"
    );
    assert!(!told.contains("marked the above moments"));
    // Handed over once.
    let status = root(seen.iter().rev().find(|v| drained(v)).unwrap());
    assert_eq!(status["control"], "BROWSER_CONTROL_AGENT");
    server.close().await;
}

/// A server with the root's browser running and in the human's hands.
async fn taken(steps: Value) -> (tempfile::TempDir, Arc<Server>, FakeFirefox, String) {
    let (dir, server, fake) = serving(steps).await;
    let id = create(&server).await;
    ok(
        &server,
        "ControlBrowser",
        about(&id, json!({ "action": "BROWSER_CONTROL_ACTION_TAKE" })),
    )
    .await;
    (dir, server, fake, id)
}

/// Titles change without an event, so a watched, running browser is asked
/// now and then; and what did not change is not published again, however
/// often something says it might have.
#[tokio::test]
async fn a_watched_browser_is_kept_current_without_repeating_itself() {
    let (_dir, server, fake) = serving(json!([])).await;
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    ok(&server, "OpenBrowser", about(&id, json!({}))).await;
    until(&mut tab, |v| root(v)["tabs"][0]["title"] == "Shop").await;

    // Nothing announces this: only asking finds it.
    fake.set_page("tab-1", "https://shop.test/", "Shop (2 items)");
    until(&mut tab, |v| {
        root(v)["tabs"][0]["title"] == "Shop (2 items)"
    })
    .await;

    // A burst of announcements with one change among them: published once.
    fake.set_page("tab-1", "https://shop.test/", "Shop (3 items)");
    for _ in 0..5 {
        fake.load("tab-1", "https://shop.test/");
    }
    until(&mut tab, |v| {
        root(v)["tabs"][0]["title"] == "Shop (3 items)"
    })
    .await;
    // Long enough for the burst's stragglers and a poll, neither of which
    // has anything new to say.
    let quiet = crate::conversation::BROWSER_POLL
        + crate::conversation::BROWSER_SETTLE
        + Duration::from_millis(500);
    let again = tokio::time::timeout(quiet, async {
        loop {
            let v = next(&mut tab).await;
            if v.get("browsers").is_some() {
                return v;
            }
        }
    })
    .await;
    assert!(again.is_err(), "published again: {again:?}");
    server.close().await;
}

/// The pane splits input to fit what the server takes: 512 events, and 64 KiB
/// of text in one event, reach Firefox; one more of either is refused whole.
#[tokio::test]
async fn input_up_to_its_limits_reaches_firefox_and_no_further() {
    let (_dir, server, fake, id) = taken(json!([])).await;
    let keys = |n: usize| -> Vec<Value> {
        (0..n)
            .map(|i| {
                let r#type = if i % 2 == 0 { "TYPE_DOWN" } else { "TYPE_UP" };
                json!({ "key": { "type": r#type, "key": "a" } })
            })
            .collect()
    };
    ok(
        &server,
        "BrowserInput",
        about(&id, json!({ "events": keys(512) })),
    )
    .await;
    let sent = fake.params_of("input.performActions");
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0]["actions"][0]["actions"].as_array().unwrap().len(),
        512
    );
    assert_eq!(
        rpc(
            &server,
            "BrowserInput",
            about(&id, json!({ "events": keys(513) }))
        )
        .await
        .unwrap_err(),
        "invalid_argument"
    );

    let most = "x".repeat(64 * 1024);
    ok(
        &server,
        "BrowserInput",
        about(&id, json!({ "events": [{ "text": most }] })),
    )
    .await;
    let typed = fake.params_of("input.performActions").pop().unwrap();
    assert_eq!(
        typed["actions"][0]["actions"].as_array().unwrap().len(),
        2 * 64 * 1024,
        "every character pressed and let go"
    );
    let over = "x".repeat(64 * 1024 + 1);
    assert_eq!(
        rpc(
            &server,
            "BrowserInput",
            about(&id, json!({ "events": [{ "text": over }] })),
        )
        .await
        .unwrap_err(),
        "invalid_argument"
    );
    assert_eq!(
        fake.count("input.performActions"),
        2,
        "a refusal sent nothing"
    );
    server.close().await;
}

/// Each kind of input arrives as what it says, an event this server does not
/// know is skipped, every request bound holds, and discarding drops steps.
#[tokio::test]
async fn input_arrives_as_sent_and_every_bound_holds() {
    let (_dir, server, fake, id) = taken(json!([])).await;
    ok(
        &server,
        "BrowserInput",
        about(
            &id,
            json!({ "events": [
                { "history": "BROWSER_HISTORY_BACK" },
                {},
                { "history": "BROWSER_HISTORY_FORWARD" },
            ] }),
        ),
    )
    .await;
    assert_eq!(
        fake.params_of("browsingContext.traverseHistory"),
        [
            json!({ "context": "tab-1", "delta": -1 }),
            json!({ "context": "tab-1", "delta": 1 }),
        ]
    );

    let request = |events| pb::BrowserInputRequest {
        conversation_id: id.clone(),
        events,
        ..Default::default()
    };
    use pb::__buffa::oneof::browser_input_event::Kind;
    let moved = request(vec![event(Kind::Pointer(Box::new(pb::BrowserPointer {
        r#type: pb::browser_pointer::Type::TYPE_MOVE.into(),
        x: 10.4,
        y: 20.6,
        ..Default::default()
    })))]);
    binary_input(&server, moved).await.unwrap();
    assert_eq!(
        fake.params_of("input.performActions").pop().unwrap()["actions"][0]["actions"],
        json!([{ "type": "pointerMove", "x": 10, "y": 21 }])
    );
    let wheel = request(vec![event(Kind::Wheel(Box::new(pb::BrowserWheel {
        x: f64::NAN,
        delta_y: 10.0,
        ..Default::default()
    })))]);
    assert_eq!(
        binary_input(&server, wheel).await.err().as_deref(),
        Some("invalid_argument")
    );
    ok(
        &server,
        "BrowserInput",
        about(
            &id,
            json!({ "events": [
                { "key": { "type": "TYPE_DOWN", "key": "Enter" } },
                { "key": { "type": "TYPE_UP", "key": "Enter" } },
            ] }),
        ),
    )
    .await;
    assert_eq!(
        fake.params_of("input.performActions").pop().unwrap()["actions"][0]["actions"],
        json!([
            { "type": "keyDown", "value": "\u{E007}" },
            { "type": "keyUp", "value": "\u{E007}" },
        ])
    );

    let long = |n: usize| "x".repeat(n);
    let mark = "BROWSER_CONTROL_ACTION_MARK";
    for (method, extra) in [
        ("OpenBrowser", json!({ "agent": long(65) })),
        ("BrowserInput", json!({ "tab": long(129), "events": [] })),
        ("StartBrowserStream", json!({ "tab": long(129) })),
        (
            "AnswerBrowserStream",
            json!({ "streamId": long(65), "answerSdp": "v=0" }),
        ),
        (
            "AnswerBrowserStream",
            json!({ "streamId": "s", "answerSdp": long(64 * 1024 + 1) }),
        ),
        (
            "SwitchBrowserStream",
            json!({ "streamId": long(65), "tab": "tab-1" }),
        ),
        (
            "SwitchBrowserStream",
            json!({ "streamId": "s", "tab": long(129) }),
        ),
        ("StopBrowserStream", json!({ "streamId": long(65) })),
        (
            "ControlBrowser",
            json!({ "action": mark, "note": long(2001) }),
        ),
        (
            "ControlBrowser",
            json!({ "action": mark, "tab": long(129) }),
        ),
    ] {
        assert_eq!(
            rpc(&server, method, about(&id, extra.clone()))
                .await
                .unwrap_err(),
            "invalid_argument",
            "{method} {extra}"
        );
    }
    for query in [
        format!("conversation={id}&agent={}", long(65)),
        format!("conversation={id}&tab={}", long(129)),
    ] {
        assert_eq!(
            frame(&server, &query).await.status(),
            StatusCode::BAD_REQUEST
        );
    }

    // A note at its bound is a note; discarding drops it with the rest.
    ok(
        &server,
        "ControlBrowser",
        about(&id, json!({ "action": mark, "note": long(2000) })),
    )
    .await;
    let browser = server.hub.live(&id).unwrap().browser("").unwrap();
    assert!(
        browser.status().await.recorded_steps >= 3,
        "back, forward, mark"
    );
    ok(
        &server,
        "ControlBrowser",
        about(&id, json!({ "action": "BROWSER_CONTROL_ACTION_DISCARD" })),
    )
    .await;
    assert_eq!(browser.status().await.recorded_steps, 0);
    drop(browser);
    server.close().await;
}

/// A viewer is offered first the candidate on the address it reached this
/// server by, a VPN's say, ahead of container bridges it cannot reach;
/// nothing else in the offer changes.
#[tokio::test]
async fn a_stream_offers_first_the_address_the_viewer_came_by() {
    let (_dir, server, _fake) = serving(json!([])).await;
    let id = create(&server).await;
    ok(&server, "OpenBrowser", about(&id, json!({}))).await;
    let start = async |reached: Option<std::net::IpAddr>| {
        let mut req = rpc_request("StartBrowserStream", about(&id, json!({})));
        // What `axum::serve` attaches to every request of a connection.
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(crate::Reached(reached)));
        let reply = rpc_reply(call(&server, req).await).await.unwrap();
        reply["offerSdp"].as_str().unwrap().to_string()
    };

    let over_vpn = start(Some("100.64.0.7".parse().unwrap())).await;
    let expected = testing::OFFER
        .replace(
            "a=candidate:1 1 UDP 2122187007 100.64.0.7",
            "a=candidate:1 1 UDP 2130706431 100.64.0.7",
        )
        .replace(
            "a=candidate:1 2 UDP 2122187006 100.64.0.7",
            "a=candidate:1 2 UDP 2130706430 100.64.0.7",
        );
    assert_ne!(expected, testing::OFFER);
    assert_eq!(over_vpn, expected);
    // An address Firefox offers nothing on, or none known: as Firefox made it.
    assert_eq!(
        start(Some("192.0.2.1".parse().unwrap())).await,
        testing::OFFER
    );
    assert_eq!(start(None).await, testing::OFFER);
    server.close().await;
}

/// `request` over a TCP connection of its own from `from` to `address`, as
/// a browser's arrives at `Server::serve`. Linux only, as its one user.
#[cfg(target_os = "linux")]
async fn over_tcp(
    address: std::net::SocketAddr,
    from: std::net::IpAddr,
    request: Request<Body>,
) -> Response {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let socket = match from {
        std::net::IpAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
        std::net::IpAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
    }
    .unwrap();
    socket.bind((from, 0).into()).unwrap();
    let mut stream = socket.connect(address).await.unwrap();
    let (parts, body) = request.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    let mut head = format!("{} {} HTTP/1.1\r\n", parts.method, parts.uri);
    for (name, value) in &parts.headers {
        head.push_str(&format!("{name}: {}\r\n", value.to_str().unwrap()));
    }
    head.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&body).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("an HTTP response");
    let head = String::from_utf8_lossy(&raw[..end]).to_string();
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in {head}"));
    let mut response = Response::builder().status(status);
    let mut chunked = false;
    for (name, value) in lines.filter_map(|line| line.split_once(':')) {
        if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.trim().eq_ignore_ascii_case("chunked");
            continue;
        }
        response = response.header(name.trim(), value.trim());
    }
    let mut rest = &raw[end + 4..];
    if !chunked {
        return response.body(Body::from(rest.to_vec())).unwrap();
    }
    // Each chunk: its size in hex, a line, then that many bytes and a line.
    let mut body = Vec::new();
    loop {
        let line = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("a chunk size");
        let size = std::str::from_utf8(&rest[..line])
            .ok()
            .and_then(|size| usize::from_str_radix(size.trim(), 16).ok())
            .expect("a chunk size in hex");
        if size == 0 {
            break;
        }
        body.extend_from_slice(&rest[line + 2..line + 2 + size]);
        rest = &rest[line + 2 + size + 2..];
    }
    response.body(Body::from(body)).unwrap()
}

/// Through `Server::serve`, as a viewer's connection arrives: the address it
/// reached the server on puts that candidate first, not the viewer's own
/// address; an IPv4 address reached on a dual-stack listener is that IPv4
/// address.
// Linux only: the viewer connects from 127.0.0.2, and macOS's loopback has
// only 127.0.0.1.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_served_stream_offers_first_the_address_the_connection_reached() {
    let (_dir, server, _fake) = serving(json!([])).await;
    let id = create(&server).await;
    ok(&server, "OpenBrowser", about(&id, json!({}))).await;
    // Dual-stack where the system makes `[::]` so: IPv4 is seen there as
    // `::ffff:127.0.0.1`.
    let dual_stack = std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only")
        .is_ok_and(|only| only.trim() == "0");
    let listener = match tokio::net::TcpListener::bind("[::]:0").await {
        Ok(listener) if dual_stack => listener,
        _ => tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
    };
    let dual_stack = listener.local_addr().unwrap().is_ipv6();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let served = {
        let server = server.clone();
        tokio::spawn(async move {
            server
                .serve(listener, async {
                    let _ = stopped.await;
                })
                .await
        })
    };

    // From 127.0.0.2 to 127.0.0.1: Firefox has a candidate only on the
    // address the connection reached.
    let response = over_tcp(
        ([127, 0, 0, 1], port).into(),
        [127, 0, 0, 2].into(),
        rpc_request("StartBrowserStream", about(&id, json!({}))),
    )
    .await;
    let reply = rpc_reply(response).await.unwrap();
    let expected = testing::OFFER.replace(
        "a=candidate:3 1 UDP 2122121471 127.0.0.1",
        "a=candidate:3 1 UDP 2130706431 127.0.0.1",
    );
    assert_ne!(expected, testing::OFFER);
    assert_eq!(reply["offerSdp"], expected, "dual-stack: {dual_stack}");
    if !dual_stack {
        eprintln!("no dual-stack listener here: IPv4-mapped addresses untested");
    }
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
}

/// The pane learns whether a click left somewhere to type, to raise a
/// phone's keyboard, following focus into a frame; input with no click says
/// nothing either way.
#[tokio::test]
async fn a_click_answers_whether_it_left_somewhere_to_type() {
    let (_dir, server, fake, id) = taken(json!([])).await;
    fake.set_focus("tab-1", testing::Focus::Editable(true));
    let answer = binary_input(&server, click(&id, 120.0, 40.0))
        .await
        .unwrap();
    assert_eq!(answer.editable, Some(true));
    fake.set_focus("tab-1", testing::Focus::Editable(false));
    let answer = binary_input(&server, click(&id, 120.0, 40.0))
        .await
        .unwrap();
    assert_eq!(answer.editable, Some(false));
    // Only the frame focus went into can say yes.
    fake.set_focus("tab-1", testing::Focus::Frame("frame-1".into()));
    fake.set_focus("frame-1", testing::Focus::Editable(true));
    let answer = binary_input(&server, click(&id, 120.0, 40.0))
        .await
        .unwrap();
    assert_eq!(answer.editable, Some(true));
    assert_eq!(fake.focus_asked(), ["tab-1", "tab-1", "tab-1", "frame-1"]);
    let typed = pb::BrowserInputRequest {
        conversation_id: id.clone(),
        events: vec![event(pb::__buffa::oneof::browser_input_event::Kind::Text(
            "shoes".into(),
        ))],
        ..Default::default()
    };
    let answer = binary_input(&server, typed).await.unwrap();
    assert_eq!(answer.editable, None);
    server.close().await;
}

/// An open abandoned while it lists its browsers, one slow to say what tabs
/// it has, leaves nothing of itself running: the conversation's journal is
/// free, and it opens again.
#[tokio::test]
async fn an_open_abandoned_while_listing_browsers_leaves_nothing_running() {
    let fake = FakeFirefox::start().await;
    let catalog = bruh_browser::BrowserCatalog::new();
    let browser = Arc::new(fake.browser().with_catalog(catalog.clone()));
    catalog.register(bruh_agents::ROOT, &browser);
    let (dir, server, closed) =
        fixture_sharing(json!([{ "text": "hello" }]), browser.clone(), catalog);
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    send(&server, &id, "hi").await;
    until(&mut tab, turn_ended("root")).await;
    drop(tab);
    tokio::time::sleep(Duration::from_millis(20)).await;
    server.hub.reap(Duration::ZERO).await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);

    // Its browser runs, and is slow to list its tabs.
    let ctx = ToolCtx {
        cwd: dir.path().into(),
    };
    match browser.run(json!({ "action": "screenshot" }), &ctx).await {
        ToolOut::Done(done) => assert!(!done.is_error, "{}", done.text),
        ToolOut::Deferred(_) => panic!("a screenshot deferred"),
    }
    let held = fake.hold("browsingContext.getTree");
    let open = crate::conversation::Conversation::open(&server, id.clone(), None, None);
    tokio::select! {
        opened = open => panic!("opened without listing its browsers: {:?}", opened.err()),
        () = held.arrived() => {}
    }
    held.release();

    let again = server.hub.get(&server, &id).await;
    assert!(again.is_ok(), "{:?}", again.err());
    drop(again);
    server.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 2);
}
