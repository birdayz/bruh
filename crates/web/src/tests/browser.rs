//! The live browser pane's server side (RFC 0026): browsers on the `Watch`
//! stream, commands that fail cleanly when nothing runs, frames as plain
//! bytes, and the human's browser activity riding along with their message.
use super::*;
use crate::proto::bruh::web::v1 as pb;

fn browsing(agents: bool, steps: Value) -> (tempfile::TempDir, Arc<Server>) {
    let missing = std::env::temp_dir().join("bruh-web-tests-no-such-firefox");
    let (dir, server, _) = fixture_browsing(steps, agents, None, Some(missing));
    (dir, server)
}

fn browsers(snapshot: &Value) -> Vec<Value> {
    snapshot["snapshot"]["browsers"]["browsers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn a_conversation_lists_its_browser_without_starting_it() {
    let (_dir, server) = browsing(false, json!([]));
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    let listed = browsers(&snapshot);
    assert_eq!(listed.len(), 1, "{snapshot}");
    let root = &listed[0];
    assert_eq!(root["agent"], "root");
    assert!(root.get("running").is_none(), "nothing started: {root}");
    assert_eq!(root["viewportWidth"], 1280);
    assert_eq!(root["viewportHeight"], 800);
    assert_eq!(root["control"], "BROWSER_CONTROL_AGENT");
    assert!(
        root.get("tabs").is_none() && root.get("webrtc").is_none(),
        "{root}"
    );
    server.close().await;
}

#[tokio::test]
async fn browser_commands_fail_cleanly_while_nothing_runs() {
    let (_dir, server) = browsing(false, json!([]));
    let id = create(&server).await;
    let at = |extra: Value| about(&id, extra);
    // Input needs control, and control or streams need a running Firefox.
    let input = at(json!({ "events": [{ "history": "BROWSER_HISTORY_BACK" }] }));
    assert_eq!(
        rpc(&server, "BrowserInput", input).await.unwrap_err(),
        "failed_precondition"
    );
    assert_eq!(
        rpc(&server, "StartBrowserStream", at(json!({})))
            .await
            .unwrap_err(),
        "failed_precondition"
    );
    assert_eq!(
        rpc(
            &server,
            "ControlBrowser",
            at(json!({ "action": "BROWSER_CONTROL_ACTION_PRIVATE_ON" }))
        )
        .await
        .unwrap_err(),
        "failed_precondition"
    );
    assert_eq!(
        rpc(
            &server,
            "ControlBrowser",
            at(json!({ "action": "BROWSER_CONTROL_ACTION_UNSPECIFIED" }))
        )
        .await
        .unwrap_err(),
        "invalid_argument"
    );
    // Discarding nothing is fine; a stream nobody started is already stopped.
    ok(
        &server,
        "ControlBrowser",
        at(json!({ "action": "BROWSER_CONTROL_ACTION_DISCARD" })),
    )
    .await;
    ok(
        &server,
        "StopBrowserStream",
        at(json!({ "streamId": "never" })),
    )
    .await;
    // Firefox that is not there says so, as data.
    assert_eq!(
        rpc(&server, "OpenBrowser", at(json!({})))
            .await
            .unwrap_err(),
        "failed_precondition"
    );
    // A taken control that cannot start a browser is not left taken.
    assert_eq!(
        rpc(
            &server,
            "ControlBrowser",
            at(json!({ "action": "BROWSER_CONTROL_ACTION_TAKE" }))
        )
        .await
        .unwrap_err(),
        "failed_precondition"
    );
    // Read from the browser: a published status trails it by design.
    let conversation = server.hub.live(&id).unwrap();
    assert!(
        !conversation.browser("").unwrap().status().await.human,
        "control stayed with the human"
    );
    drop(conversation);

    // Agents without a browser, and conversations without browsers at all.
    assert_eq!(
        rpc(&server, "OpenBrowser", at(json!({ "agent": "nobody" })))
            .await
            .unwrap_err(),
        "not_found"
    );
    assert_eq!(
        frame(&server, &format!("conversation={id}")).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        frame(&server, &format!("conversation={id}&agent=nobody"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        frame(&server, "conversation=never-opened").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        frame(&server, "conversation=../x").await.status(),
        StatusCode::BAD_REQUEST
    );
    // The same answers over `GetBrowserFrame`, the attached terminal's.
    let ask = |agent: &str, tab: usize, quality: Option<u32>| pb::GetBrowserFrameRequest {
        conversation_id: id.clone(),
        agent: agent.into(),
        tab: "t".repeat(tab),
        quality,
        ..Default::default()
    };
    assert_eq!(
        rpc_frame(&server, ask("", 0, Some(60))).await.unwrap_err(),
        "failed_precondition"
    );
    assert_eq!(
        rpc_frame(&server, ask("nobody", 0, None))
            .await
            .unwrap_err(),
        "not_found"
    );
    assert_eq!(
        rpc_frame(&server, ask("", 129, None)).await.unwrap_err(),
        "invalid_argument"
    );
    for quality in [0, 101] {
        assert_eq!(
            rpc_frame(&server, ask("", 0, Some(quality)))
                .await
                .unwrap_err(),
            "invalid_argument"
        );
    }
    assert_eq!(
        rpc_frame(
            &server,
            pb::GetBrowserFrameRequest {
                conversation_id: "never-opened".into(),
                ..Default::default()
            }
        )
        .await
        .unwrap_err(),
        "not_found"
    );
    server.close().await;

    let (_dir, plain, _) = fixture(json!([]));
    let id = create(&plain).await;
    assert_eq!(
        rpc(&plain, "OpenBrowser", json!({ "conversationId": id }))
            .await
            .unwrap_err(),
        "not_found"
    );
    let snapshot = next(&mut watch(&plain, &id).await).await;
    assert!(browsers(&snapshot).is_empty(), "{snapshot}");
    plain.close().await;
}

#[tokio::test]
async fn malformed_input_is_refused_before_it_reaches_a_browser() {
    let (_dir, server) = browsing(false, json!([]));
    let id = create(&server).await;
    for events in [
        json!([{ "navigate": "  " }]),
        json!([{ "key": { "type": "TYPE_DOWN", "key": "x".repeat(40) } }]),
    ] {
        assert_eq!(
            rpc(
                &server,
                "BrowserInput",
                json!({ "conversationId": id, "events": events })
            )
            .await
            .unwrap_err(),
            "invalid_argument",
            "{events}"
        );
    }
    let many: Vec<Value> = (0..600).map(|_| json!({ "text": "x" })).collect();
    assert_eq!(
        rpc(
            &server,
            "BrowserInput",
            json!({ "conversationId": id, "events": many })
        )
        .await
        .unwrap_err(),
        "invalid_argument"
    );
    let button = pb::BrowserInputRequest {
        conversation_id: id.clone(),
        events: vec![event(
            pb::__buffa::oneof::browser_input_event::Kind::Pointer(Box::new(pb::BrowserPointer {
                r#type: pb::browser_pointer::Type::TYPE_DOWN.into(),
                button: 9,
                ..Default::default()
            })),
        )],
        ..Default::default()
    };
    assert_eq!(
        binary_input(&server, button).await.err().as_deref(),
        Some("invalid_argument")
    );
    server.close().await;
}

#[tokio::test]
async fn an_agents_browser_is_listed_under_its_name() {
    let (_dir, server) = browsing(
        true,
        json!([
            {"calls":[{"id":"c1","name":"script","args":"{\"op\":\"agents.spawn\",\"args\":{\"name\":\"helper\",\"task\":\"say hi\"}}"}]},
            {"agent":"helper","text":"hi from helper"},
            {"text":"helper said hi"}
        ]),
    );
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "get a helper").await;
    let seen = until(&mut tab, |v| {
        v["browsers"]["browsers"]
            .as_array()
            .is_some_and(|list| list.iter().any(|b| b["agent"] == "helper"))
    })
    .await;
    let list = seen.last().unwrap()["browsers"]["browsers"]
        .as_array()
        .unwrap()
        .clone();
    let names: Vec<_> = list.iter().map(|b| b["agent"].as_str().unwrap()).collect();
    assert_eq!(names, ["root", "helper"]);
    // Nothing started for either.
    assert!(list.iter().all(|b| b.get("running").is_none()), "{list:?}");
    server.close().await;
}

#[test]
fn a_users_message_shows_its_browser_activity_as_a_card_not_text() {
    let block = concat!(
        "\n\n<bruh-browser-activity>\n",
        r#"{"agent":"root","url":"https://a.test/","title":"A","viewport":"1280x800","#,
        r#""steps":[{"t":5,"kind":"click","summary":"Clicked button \"Pay\"","target":"button \"Pay\""}],"#,
        r#""total":3,"omitted":2}"#,
        "\n</bruh-browser-activity>\nThe user took control of your browser and did the above."
    );
    let attachments = concat!(
        "\n\n<bruh-attachments>\n",
        r#"[{"attachment":{"id":"0b4c3c8e-6f0e-4d8a-9a51-6f0a7d5f3e21","name":"a.png","size":3,"media_type":"image/png"},"path":"/x"}]"#,
        "\n</bruh-attachments>\nThese files were uploaded by the user."
    );
    let item = bruh_core::Item::Message {
        role: bruh_core::Role::User,
        text: format!("it fails here{block}{attachments}"),
        origin: None,
        opaque: None,
    };
    let pb::__buffa::oneof::entry::Kind::Message(message) =
        conversation::entry(&item).kind.unwrap()
    else {
        panic!("a message");
    };
    assert_eq!(message.text, "it fails here");
    assert_eq!(message.attachments.len(), 1);
    let activity = message.browser_activity.as_option().expect("activity");
    assert_eq!(activity.agent, "root");
    assert_eq!(activity.steps, ["Clicked button \"Pay\""]);
    assert_eq!(activity.total, 3);

    // The assistant quoting the tag is just text.
    let item = bruh_core::Item::Message {
        role: bruh_core::Role::Assistant,
        text: format!("echo{block}"),
        origin: None,
        opaque: None,
    };
    let pb::__buffa::oneof::entry::Kind::Message(message) =
        conversation::entry(&item).kind.unwrap()
    else {
        panic!("a message");
    };
    assert!(message.text.contains("<bruh-browser-activity>"));
    assert!(message.browser_activity.as_option().is_none());

    // Nor is a user message the human did not write: another agent passing
    // the block on, or the runtime. Only `Send` adds one, to the human's own.
    for origin in [
        bruh_core::item::MessageOrigin::Agent,
        bruh_core::item::MessageOrigin::Runtime,
    ] {
        let item = bruh_core::Item::Message {
            role: bruh_core::Role::User,
            text: format!("reproduce this{block}"),
            origin: Some(origin),
            opaque: None,
        };
        let pb::__buffa::oneof::entry::Kind::Message(message) =
            conversation::entry(&item).kind.unwrap()
        else {
            panic!("a message");
        };
        assert!(
            message.text.contains("<bruh-browser-activity>"),
            "{origin:?}: {}",
            message.text
        );
        assert!(message.browser_activity.as_option().is_none(), "{origin:?}");
    }
}

#[test]
fn the_activity_block_is_bounded_by_its_producer_not_the_message_limit() {
    let dir = tempfile::tempdir().unwrap();
    let uploads = uploads::Uploads::new(dir.path().into());
    let block = format!("\n\n<bruh-browser-activity>\n{}", "x".repeat(100 * 1024));
    // A message of nothing but activity is a message.
    assert_eq!(
        uploads.prompt(String::new(), &block, vec![]).unwrap(),
        block
    );
    // Text near its own limit is not pushed over it by the steps riding along.
    let near = "y".repeat(127 * 1024);
    assert_eq!(
        uploads.prompt(near.clone(), &block, vec![]).unwrap(),
        format!("{near}{block}")
    );
    // The human's own text keeps its limit.
    assert!(
        uploads
            .prompt("y".repeat(129 * 1024), &block, vec![])
            .is_err()
    );
    assert!(uploads.prompt("  ".into(), "", vec![]).is_err());
}

/// The whole path with a real Firefox: take control over RPC, click and type
/// through `BrowserInput`, then send a message and find the steps on the
/// human's message card and in what the model was given.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real Firefox"]
async fn a_takeover_rides_along_with_the_next_message() {
    // BRUH_FIREFOX, or `firefox` on PATH.
    let binary = std::env::var_os("BRUH_FIREFOX")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "firefox".into());
    let (dir, server, _) = fixture_browsing(
        json!([{"text":"I see what you did"}]),
        false,
        None,
        Some(binary),
    );
    let page = dir.path().join("page.html");
    std::fs::write(
        &page,
        r#"<!doctype html><title>shop</title>
        <button id="apply" style="position:absolute;left:100px;top:100px;width:200px;height:60px">Apply coupon</button>
        <input id="code" aria-label="Promo code" style="position:absolute;left:100px;top:200px;width:300px;height:30px">"#,
    )
    .unwrap();
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    let at = |extra: Value| about(&id, extra);

    ok(
        &server,
        "ControlBrowser",
        at(json!({ "action": "BROWSER_CONTROL_ACTION_TAKE" })),
    )
    .await;
    let seen = until(&mut tab, |v| {
        v["browsers"]["browsers"][0]["control"] == "BROWSER_CONTROL_HUMAN"
            && v["browsers"]["browsers"][0]["running"] == true
    })
    .await;
    let status = &seen.last().unwrap()["browsers"]["browsers"][0];
    assert_eq!(status["webrtc"], true, "{status}");
    let url = format!("file://{}", page.display());
    ok(
        &server,
        "BrowserInput",
        at(json!({ "events": [{ "navigate": url }] })),
    )
    .await;
    until(&mut tab, |v| {
        v["browsers"]["browsers"][0]["tabs"][0]["title"] == "shop"
    })
    .await;

    // A frame, as bytes.
    let response = frame(&server, &format!("conversation={id}&quality=60")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "image/jpeg");
    let etag = response.headers()["etag"].to_str().unwrap().to_string();
    let response = frame(
        &server,
        &format!("conversation={id}&quality=60&since={etag}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    binary_input(&server, click(&id, 200.0, 130.0))
        .await
        .unwrap();
    binary_input(&server, click(&id, 250.0, 215.0))
        .await
        .unwrap();
    ok(
        &server,
        "BrowserInput",
        at(json!({ "events": [{ "text": "SAVE20" }] })),
    )
    .await;
    ok(
        &server,
        "BrowserInput",
        at(json!({ "events": [
            { "key": { "type": "TYPE_DOWN", "key": "Enter" } },
            { "key": { "type": "TYPE_UP", "key": "Enter" } },
        ] })),
    )
    .await;
    until(&mut tab, |v| {
        v["browsers"]["browsers"][0]["recordedSteps"]
            .as_u64()
            .unwrap_or(0)
            >= 4
    })
    .await;
    ok(
        &server,
        "ControlBrowser",
        at(json!({ "action": "BROWSER_CONTROL_ACTION_RELEASE" })),
    )
    .await;

    // Nothing typed: the activity is the message.
    ok(&server, "Send", at(json!({ "text": "" }))).await;
    let seen = until(&mut tab, turn_ended("root")).await;
    let message = entries(&seen, "root")
        .into_iter()
        .find(|e| e["message"]["role"] == "ROLE_USER")
        .expect("the human's message")
        .clone();
    let activity = &message["message"]["browserActivity"];
    let steps: Vec<&str> = activity["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert!(
        steps.contains(&"Clicked button \"Apply coupon\""),
        "{steps:?}"
    );
    assert!(
        steps.contains(&"Typed \"SAVE20\" into textbox \"Promo code\""),
        "{steps:?}"
    );
    assert!(message["message"].get("text").is_none(), "{message}");
    assert!(
        journal(&dir).contains("<bruh-browser-activity>"),
        "the model was told"
    );
    // Handed back, and handed over once.
    until(&mut tab, |v| {
        let status = &v["browsers"]["browsers"][0];
        status["control"] == "BROWSER_CONTROL_AGENT" && status.get("recordedSteps").is_none()
    })
    .await;
    server.close().await;
}

/// Fractional coordinates, as the client sends them, through the server's
/// own decoding. The client sends input in binary, because with serde_json's
/// `arbitrary_precision` on — as in the shipped binary, and in these tests —
/// buffa's JSON decoding cannot read a number at all.
#[tokio::test]
async fn viewer_input_decodes_from_what_the_client_sends() {
    use pb::__buffa::oneof::browser_input_event::Kind;
    let (_dir, server) = browsing(false, json!([]));
    let id = create(&server).await;
    let request = pb::BrowserInputRequest {
        conversation_id: id.clone(),
        events: vec![
            event(Kind::Pointer(Box::new(pb::BrowserPointer {
                r#type: pb::browser_pointer::Type::TYPE_DOWN.into(),
                x: 279.3559928443649,
                y: 239.71377459749556,
                button: 2,
                ..Default::default()
            }))),
            event(Kind::Wheel(Box::new(pb::BrowserWheel {
                x: 1.5,
                y: 2.5,
                delta_y: 120.25,
                ..Default::default()
            }))),
            event(Kind::Text("hi".into())),
        ],
        ..Default::default()
    };
    // Decoded and checked: refused only because nobody took control.
    assert_eq!(
        binary_input(&server, request).await.err().as_deref(),
        Some("failed_precondition")
    );

    // The reason it is binary. Should this start passing, JSON would do too.
    let json = json!({ "conversationId": id, "events": [
        { "pointer": { "type": "TYPE_MOVE", "x": 279.5, "y": 239.5 } },
    ] });
    assert_eq!(
        rpc(&server, "BrowserInput", json).await.unwrap_err(),
        "invalid_argument"
    );
    server.close().await;
}

/// Steps recorded in the root's browser, put there as a takeover would.
fn seed_steps(server: &Arc<Server>, id: &str, summaries: &[&str]) {
    seed_steps_of(server, id, "root", summaries);
}

/// Steps recorded in `agent`'s browser, put there as a takeover would.
fn seed_steps_of(server: &Arc<Server>, id: &str, agent: &str, summaries: &[&str]) {
    let steps: Vec<Value> = summaries
        .iter()
        .enumerate()
        .map(|(t, summary)| json!({ "t": t, "kind": "click", "summary": summary }))
        .collect();
    let activity: bruh_browser::live::Activity = serde_json::from_value(json!({
        "agent": agent, "url": "", "title": "", "viewport": "1280x800",
        "steps": steps, "omitted": 0, "held": false, "taken": true,
    }))
    .unwrap();
    server
        .hub
        .live(id)
        .expect("open")
        .restore_browser_activity(activity);
}

/// How many steps `agent`'s browser holds now: read from the browser, not
/// from a debounced publication that could still say what it said before.
async fn steps_of(server: &Arc<Server>, id: &str, agent: &str) -> usize {
    let conversation = server.hub.live(id).expect("open");
    conversation
        .browser(agent)
        .expect("a browser")
        .status()
        .await
        .recorded_steps
}

async fn steps_waiting(server: &Arc<Server>, id: &str) -> usize {
    steps_of(server, id, "").await
}

#[tokio::test]
async fn steps_ride_with_the_next_message_and_wait_when_it_is_refused() {
    let (dir, server) = browsing(false, json!([{ "text": "seen" }]));
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    seed_steps(
        &server,
        &id,
        &["Clicked button \"Pay\"", "Typed \"4\" into textbox \"Qty\""],
    );
    assert_eq!(steps_waiting(&server, &id).await, 2);

    // A message refused goes nowhere, and the steps wait for the next one.
    assert_eq!(
        rpc(
            &server,
            "Send",
            about(&id, json!({ "text": "x", "attachmentIds": ["not-an-id"] }))
        )
        .await
        .unwrap_err(),
        "invalid_argument"
    );
    assert_eq!(steps_waiting(&server, &id).await, 2);
    // A command is an instruction to the harness, not a message: it takes no
    // steps along.
    ok(&server, "Send", about(&id, json!({ "text": ":ping" }))).await;
    until(&mut tab, |v| {
        v["agent"]["notice"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("pong"))
    })
    .await;
    assert_eq!(steps_waiting(&server, &id).await, 2);
    // Another agent's message takes another agent's steps: none.
    assert!(
        rpc(
            &server,
            "Send",
            about(&id, json!({ "text": "hi", "agent": "nobody" }))
        )
        .await
        .is_err()
    );
    assert_eq!(steps_waiting(&server, &id).await, 2);

    // Sent with an attachment: text, then the steps, then the manifest.
    let mut upload = request("POST", "/api/uploads?name=notes.txt");
    *upload.body_mut() = Body::from("an attached note");
    let file: uploads::Attachment =
        serde_json::from_value(body(call(&server, upload).await).await).unwrap();
    ok(
        &server,
        "Send",
        about(
            &id,
            json!({ "text": "it fails here", "attachmentIds": [file.id] }),
        ),
    )
    .await;
    let seen = until(&mut tab, turn_ended("root")).await;
    let message = entries(&seen, "root")
        .into_iter()
        .find(|e| e["message"]["role"] == "ROLE_USER")
        .expect("the human's message")
        .clone();
    assert_eq!(message["message"]["text"], "it fails here");
    assert_eq!(
        message["message"]["attachments"].as_array().unwrap().len(),
        1
    );
    let activity = &message["message"]["browserActivity"];
    assert_eq!(activity["total"], 2);
    assert_eq!(activity["steps"][0], "Clicked button \"Pay\"");
    let saved = journal(&dir);
    let block = saved
        .find("<bruh-browser-activity>")
        .expect("the model was told");
    let manifest = saved
        .find("<bruh-attachments>")
        .expect("and given the file");
    assert!(
        block < manifest,
        "steps before the manifest display_prompt strips"
    );
    assert!(!saved.contains(":ping\\n\\n<bruh-browser-activity>"));
    // Handed over once.
    assert_eq!(steps_waiting(&server, &id).await, 0);
    server.close().await;
}

/// With attachments, what starts like a command is a message the model gets,
/// and the steps go with it.
#[tokio::test]
async fn a_command_sent_with_an_attachment_is_a_message_and_carries_the_steps() {
    let (dir, server) = browsing(false, json!([{ "text": "seen" }]));
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    seed_steps(&server, &id, &["Clicked button \"Pay\""]);
    let mut upload = request("POST", "/api/uploads?name=notes.txt");
    *upload.body_mut() = Body::from("an attached note");
    let file: uploads::Attachment =
        serde_json::from_value(body(call(&server, upload).await).await).unwrap();
    ok(
        &server,
        "Send",
        about(&id, json!({ "text": ":ping", "attachmentIds": [file.id] })),
    )
    .await;
    let seen = until(&mut tab, turn_ended("root")).await;
    let message = entries(&seen, "root")
        .into_iter()
        .find(|e| e["message"]["role"] == "ROLE_USER")
        .expect("sent as a message")
        .clone();
    assert_eq!(message["message"]["text"], ":ping");
    assert_eq!(
        message["message"]["browserActivity"]["steps"],
        json!(["Clicked button \"Pay\""]),
        "{message}"
    );
    assert!(journal(&dir).contains("<bruh-browser-activity>"));
    assert_eq!(steps_waiting(&server, &id).await, 0);
    server.close().await;
}

#[test]
fn input_events_map_onto_the_browsers_input_or_are_refused() {
    use bruh_browser::live::{Input, Pointer};
    use pb::__buffa::oneof::browser_input_event::Kind;
    let pointer = |r#type: pb::browser_pointer::Type, x: f64, y: f64, button: u32| {
        Kind::Pointer(Box::new(pb::BrowserPointer {
            r#type: r#type.into(),
            x,
            y,
            button,
            ..Default::default()
        }))
    };
    let map = |kind| crate::rpc::browser_input(kind).map_err(|e| e.to_string());
    assert_eq!(
        map(pointer(
            pb::browser_pointer::Type::TYPE_DOWN,
            279.35,
            239.75,
            2
        ))
        .unwrap(),
        Some(Input::Pointer {
            kind: Pointer::Down,
            x: 279.35,
            y: 239.75,
            button: 2
        })
    );
    assert_eq!(
        map(pointer(
            pb::browser_pointer::Type::TYPE_UNSPECIFIED,
            1.0,
            1.0,
            0
        ))
        .unwrap(),
        None,
        "a pointer type this server does not know is skipped"
    );
    assert!(
        map(pointer(
            pb::browser_pointer::Type::TYPE_MOVE,
            f64::NAN,
            1.0,
            0
        ))
        .is_err()
    );
    assert!(map(pointer(pb::browser_pointer::Type::TYPE_MOVE, 1.0, 1.0, 5)).is_err());
    assert_eq!(
        map(Kind::Wheel(Box::new(pb::BrowserWheel {
            x: 1.5,
            y: 2.5,
            delta_x: -3.0,
            delta_y: 1e9,
            ..Default::default()
        })))
        .unwrap(),
        Some(Input::Wheel {
            x: 1.5,
            y: 2.5,
            delta_x: -3.0,
            delta_y: 10_000.0
        }),
        "an absurd wheel turn is clamped"
    );
    assert!(
        map(Kind::Wheel(Box::new(pb::BrowserWheel {
            delta_y: f64::INFINITY,
            ..Default::default()
        })))
        .is_err()
    );
    let key = |r#type: pb::browser_key::Type, key: &str| {
        Kind::Key(Box::new(pb::BrowserKey {
            r#type: r#type.into(),
            key: key.into(),
            ..Default::default()
        }))
    };
    assert_eq!(
        map(key(pb::browser_key::Type::TYPE_UP, "Enter")).unwrap(),
        Some(Input::Key {
            down: false,
            key: "Enter".into()
        })
    );
    assert_eq!(
        map(key(pb::browser_key::Type::TYPE_UNSPECIFIED, "a")).unwrap(),
        None
    );
    assert_eq!(
        map(Kind::Text("hi\n".into())).unwrap(),
        Some(Input::Text("hi\n".into()))
    );
    assert!(map(Kind::Text("x".repeat(65 * 1024))).is_err());
    assert_eq!(
        map(Kind::Navigate("example.test".into())).unwrap(),
        Some(Input::Navigate("example.test".into()))
    );
    assert!(map(Kind::Navigate(" ".into())).is_err());
    assert_eq!(
        map(Kind::History(
            pb::BrowserHistory::BROWSER_HISTORY_RELOAD.into()
        ))
        .unwrap(),
        Some(Input::Reload)
    );
    assert_eq!(
        map(Kind::History(
            pb::BrowserHistory::BROWSER_HISTORY_UNSPECIFIED.into()
        ))
        .unwrap(),
        None
    );
    assert_eq!(
        map(Kind::SelectTab("t".into())).unwrap(),
        Some(Input::SelectTab("t".into()))
    );
    assert_eq!(
        map(Kind::CloseTab("t".into())).unwrap(),
        Some(Input::CloseTab("t".into()))
    );
    assert!(map(Kind::CloseTab("t".repeat(200))).is_err());
    assert_eq!(
        map(Kind::NewTab(Box::default())).unwrap(),
        Some(Input::NewTab(Some(String::new()))),
        "an empty address is the browser's to read as a blank tab"
    );
}

#[test]
fn a_browser_status_reaches_the_pane_whole() {
    let status = bruh_browser::live::Status {
        agent: "helper".into(),
        running: true,
        headless: true,
        viewport: (1024, 700),
        tabs: vec![bruh_browser::live::Tab {
            id: "t1".into(),
            url: "https://a.test/".into(),
            title: "A".into(),
        }],
        active_tab: Some("t1".into()),
        human: true,
        private_mode: true,
        recorded_steps: 7,
        webrtc: true,
    };
    let wire = crate::proto_conv::browser_status_to_proto(status);
    assert_eq!(wire.agent, "helper");
    assert!(wire.running && wire.headless && wire.private_mode && wire.webrtc);
    assert_eq!((wire.viewport_width, wire.viewport_height), (1024, 700));
    assert_eq!(wire.tabs.len(), 1);
    assert_eq!(
        (wire.tabs[0].id.as_str(), wire.tabs[0].title.as_str()),
        ("t1", "A")
    );
    assert_eq!(wire.active_tab, "t1");
    assert_eq!(
        wire.control.as_known(),
        Some(pb::BrowserControl::BROWSER_CONTROL_HUMAN)
    );
    assert_eq!(wire.recorded_steps, 7);
    let idle = crate::proto_conv::browser_status_to_proto(bruh_browser::live::Status {
        human: false,
        active_tab: None,
        ..Default::default()
    });
    assert_eq!(
        idle.control.as_known(),
        Some(pb::BrowserControl::BROWSER_CONTROL_AGENT)
    );
    assert_eq!(idle.active_tab, "");
}

#[tokio::test]
async fn a_message_to_another_agent_leaves_the_roots_steps_waiting() {
    let (_dir, server) = browsing(
        true,
        json!([
            {"calls":[{"id":"c1","name":"script","args":"{\"op\":\"agents.spawn\",\"args\":{\"name\":\"helper\",\"task\":\"say hi\"}}"}]},
            {"agent":"helper","text":"hi from helper"},
            {"text":"helper is here"},
            {"agent":"helper","text":"got it"}
        ]),
    );
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "get a helper").await;
    until(&mut tab, turn_ended("root")).await;
    seed_steps(&server, &id, &["Clicked button \"Pay\""]);
    seed_steps_of(&server, &id, "helper", &["Clicked link \"Docs\""]);
    assert_eq!(steps_of(&server, &id, "helper").await, 1);
    ok(
        &server,
        "Send",
        about(&id, json!({ "text": "hello helper", "agent": "helper" })),
    )
    .await;
    let seen = until(&mut tab, |v| {
        v["agent"]["agent"] == "helper" && v["agent"]["entry"]["message"]["text"] == "got it"
    })
    .await;
    let to_helper = entries(&seen, "helper")
        .into_iter()
        .find(|e| e["message"]["text"] == "hello helper")
        .expect("the message reached the helper")
        .clone();
    // The helper's own steps, and only those.
    let activity = &to_helper["message"]["browserActivity"];
    assert_eq!(activity["agent"], "helper", "{to_helper}");
    assert_eq!(
        activity["steps"],
        json!(["Clicked link \"Docs\""]),
        "{to_helper}"
    );
    assert_eq!(
        steps_of(&server, &id, "root").await,
        1,
        "they wait for the root"
    );
    assert_eq!(steps_of(&server, &id, "helper").await, 0);
    server.close().await;
}

/// The guard `Send` holds: steps it took go back unless the message was
/// queued, whatever ends the call: a refusal, or a caller that went away.
#[tokio::test]
async fn steps_taken_by_an_abandoned_send_go_back() {
    let (_dir, server) = browsing(false, json!([]));
    let id = create(&server).await;
    seed_steps(&server, &id, &["Clicked button \"Pay\"", "Pressed Enter"]);
    let conversation = server.hub.live(&id).unwrap();
    let taken = conversation.take_browser_activity("").await.expect("steps");
    assert_eq!(steps_waiting(&server, &id).await, 0, "taken");
    // Dropped as a cancelled handler future drops it, before the message went.
    drop(crate::rpc::Steps {
        conversation: &conversation,
        activity: Some(taken),
    });
    assert_eq!(steps_waiting(&server, &id).await, 2, "put back");
    // Once the message is queued, nothing goes back.
    let taken = conversation.take_browser_activity("").await.expect("steps");
    let mut sent = crate::rpc::Steps {
        conversation: &conversation,
        activity: Some(taken),
    };
    sent.activity = None;
    drop(sent);
    assert_eq!(steps_waiting(&server, &id).await, 0);
    server.close().await;
}
