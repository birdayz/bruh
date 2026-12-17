use super::*;
use crate::proto::bruh::web::v1 as pb;
use bruh_core::{session::Meta, session_store::SessionStore as _};
use std::time::Duration;

#[tokio::test]
async fn project_schedules_run_script_reminders_and_report_turn_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let source_script = json!({"steps":[
        {"calls":[{"id":"make-schedules","name":"script","args":json!({"source":r#"
            import { schedule } from 'bruh';
            if (!tools.describe('schedule').declaration.includes('schedule.runs')) throw new Error('missing discovery');
            const timing = { at: new Date(Date.now() + 1800).toISOString() };
            const job = await schedule.create({name:'Existing conversation', timing, target:{sessionId:'self'}, message:':quit'});
            await schedule.update({id:job.id, name:'Reminder'});
            if ((await schedule.get({id:job.id})).message !== ':quit') throw new Error('missing message');
            const {sessions: [remote]} = await sessions.search({query:'Remote status check'});
            await schedule.create({name:'Standalone', timing, target:{sessionId:remote.id}, message:'Update from the scheduler'});
            return await schedule.create({name:'New conversation', timing, message:'Check the build'});
        "#}).to_string()}]},
        {"text":"Scheduled the requests."},
        {"text":"Reminder handled."},
    ]});
    let new_script = json!({"steps":[{"error":"simulated provider failure","retryable":false}]});
    let factory = Arc::new(switching::SwitchFactory::new(vec![
        source_script.to_string(),
        new_script.to_string(),
    ]));
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        tmp.path().to_owned(),
        tmp.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(tmp.path()).unwrap());
    let remote_path = options.directory.join("remote.jsonl");
    let remote_provider = Arc::new(Mock::new(
        serde_json::from_value(json!({"steps":[{"text":"Remote handled."}]})).unwrap(),
    ));
    let remote = Agent::new(
        remote_provider,
        bruh_core::Registry::new(),
        ToolCtx {
            cwd: tmp.path().to_owned(),
        },
    );
    let meta = Meta {
        cwd: tmp.path().display().to_string(),
        provider: remote.provider_id(),
        model: remote.model().to_owned(),
    };
    let remote = remote.with_session(store.create(&remote_path, &meta).unwrap());
    store
        .rename(&remote_path, 0, Some("Remote status check"))
        .unwrap();
    let remote_owner = crate::session_messaging::Directory::new(&options.directory)
        .unwrap()
        .register(remote.inbox().recipient())
        .await
        .unwrap();
    let (remote_root, remote_driver) = bruh_core::driver::start_owned(remote);
    let remote_task = tokio::spawn(remote_driver);
    let server = Server::new(factory, store, options);
    let source = server.hub.create(&server, None).await.unwrap();
    let stop = CancellationToken::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = tokio::spawn({
        let server = server.clone();
        let stop = stop.clone();
        async move {
            server.serve(listener, stop.cancelled()).await.unwrap();
        }
    });
    source
        .send("", "Schedule the reminders".into(), false)
        .await
        .unwrap();
    let query = serde_urlencoded_project(tmp.path());
    let path = format!("/api/schedule-runs?{query}");
    let mut anonymous = request("GET", &path);
    anonymous.headers_mut().remove("cookie");
    assert_eq!(
        call(&server, anonymous).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let runs = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let response = call(&server, request("GET", &path)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let runs = body(response).await["runs"].as_array().unwrap().clone();
            if runs.len() == 3 && runs.iter().all(|run| run["status"] != "running") {
                break runs;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("schedules did not settle");
    let reminder = runs.iter().find(|run| run["name"] == "Reminder").unwrap();
    assert_eq!(reminder["status"], "completed", "{reminder}");
    assert_eq!(reminder["conversationId"], source.id);
    let (snapshot, _) = source.watch();
    assert_eq!(snapshot.human_turns, Some(1));
    // The script's result says what it did to the schedules, typed, in call order.
    let changes: Vec<pb::Schedule> = snapshot.agents[0]
        .transcript
        .iter()
        .find_map(|entry| match &entry.kind {
            Some(pb::__buffa::oneof::entry::Kind::ToolResult(r)) if r.id == "make-schedules" => {
                Some(r.effects.clone())
            }
            _ => None,
        })
        .expect("the script's result")
        .iter()
        .map(|any| any.unpack_if(pb::Schedule::TYPE_URL).unwrap().unwrap())
        .collect();
    use pb::schedule::{Action, Field, target::Kind};
    let summary: Vec<_> = changes
        .iter()
        .map(|c| {
            let target = c.target.as_option().unwrap();
            (
                c.action.as_known().unwrap(),
                c.name.as_str(),
                target.kind.as_known().unwrap(),
                target.session_id.is_empty(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (Action::Created, "Existing conversation", Kind::This, true),
            (Action::Updated, "Reminder", Kind::This, true),
            (Action::Created, "Standalone", Kind::Session, false),
            (Action::Created, "New conversation", Kind::New, true),
        ]
    );
    assert_eq!(changes[1].changed, [buffa::EnumValue::from(Field::Name)]);
    assert_eq!(changes[0].message, ":quit");
    assert!(changes[0].next_at.as_option().is_some());
    assert!(matches!(
        changes[3].timing,
        Some(pb::__buffa::oneof::schedule::Timing::At(_))
    ));
    assert!(snapshot.agents[0].transcript.iter().any(|entry| {
        matches!(&entry.kind, Some(pb::__buffa::oneof::entry::Kind::Message(m)) if m.text.contains(" schedule@scheduler]\n:quit"))
    }));
    let remote_run = runs.iter().find(|run| run["name"] == "Standalone").unwrap();
    assert_eq!(remote_run["status"], "completed", "{remote_run}");
    assert!(server.hub.live("remote").is_none());
    let error = runs
        .iter()
        .find(|run| run["name"] == "New conversation")
        .unwrap();
    assert_eq!(error["status"], "failed", "{error}");
    assert_ne!(error["conversationId"], source.id);
    assert_eq!(error["error"], "The conversation turn failed");
    let filtered = format!("{path}&errorsOnly=true&limit=1&offset=0");
    assert_eq!(
        body(call(&server, request("GET", &filtered)).await).await["runs"],
        json!([error])
    );
    let listed =
        body(call(&server, request("GET", &format!("/api/schedules?{query}"))).await).await;
    assert_eq!(listed["schedules"].as_array().unwrap().len(), 3);
    assert!(listed["schedules"][0].get("message").is_none());
    let global = body(
        call(
            &server,
            request("GET", "/api/schedule-runs?errorsOnly=true"),
        )
        .await,
    )
    .await;
    assert_eq!(
        global["runs"][0]["project"],
        tmp.path().display().to_string()
    );
    assert_eq!(global["runs"][0]["id"], error["id"]);
    stop.cancel();
    http.await.unwrap();
    remote_owner.close().await;
    drop(remote_root);
    let remote = remote_task.await.unwrap();
    assert_eq!(remote.human_turns(), 0);
    assert!(remote.items().iter().any(|entry| matches!(entry,
        bruh_core::Item::Message { text, origin: Some(bruh_core::item::MessageOrigin::Agent), .. }
        if text.contains("[Scheduled request]\nUpdate from the scheduler"))));
}

fn serde_urlencoded_project(path: &std::path::Path) -> String {
    // Encode all bytes so this also exercises project paths with spaces.
    let value: String = path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|byte| format!("%{byte:02X}"))
        .collect();
    format!("project={value}")
}
