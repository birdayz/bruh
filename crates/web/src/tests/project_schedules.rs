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
            let untargeted = '';
            try { await schedule.create({name:'Untargeted', timing, message:'x'}); } catch (e) { untargeted = String(e.message ?? e); }
            if (!untargeted.includes('target')) throw new Error('a schedule without a target was accepted: ' + untargeted);
            const job = await schedule.create({name:'Existing conversation', timing, target:'self', message:':quit'});
            await schedule.update({id:job.id, name:'Reminder'});
            if ((await schedule.get({id:job.id})).message !== ':quit') throw new Error('missing message');
            const {sessions: [remote]} = await sessions.search({query:'Remote status check'});
            await schedule.create({name:'Standalone', timing, target:{sessionId:remote.id}, message:'Update from the scheduler'});
            return await schedule.create({name:'New conversation', timing, target:'new', message:'Check the build'});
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
    // Bounded only against a hang: three scheduled turns, claimed on a 1 s
    // tick after a lock taken on a 5 s retry, took longer than 12 s at load
    // ~80. The loop returns as soon as they settle.
    let runs = tokio::time::timeout(Duration::from_secs(90), async {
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
    assert!(snapshot.agents[0].transcript.iter().any(|entry| {
        matches!(&entry.kind, Some(pb::__buffa::oneof::entry::Kind::Message(m))
            if m.sender.as_option().is_some_and(|s| s.name == "schedule@scheduler" && s.remote
                && s.header.ends_with(" schedule@scheduler]\n"))
                && m.text.ends_with("]\n:quit"))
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
    // The web names each target by its conversation id, for the side panel.
    let target = |name: &str| {
        listed["schedules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap()["target"]["conversationId"]
            .clone()
    };
    assert_eq!(target("Reminder"), json!(source.id));
    assert_eq!(target("Standalone"), json!("remote"));
    assert_eq!(target("New conversation"), Value::Null);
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

/// Runs `source` as a script in a fresh conversation and returns its result.
async fn script_result(tmp: &tempfile::TempDir, source: &str) -> (Arc<Server>, pb::ToolResult) {
    let script = json!({"steps":[
        {"calls":[{"id":"fx","name":"script","args":json!({"source": source}).to_string()}]},
        {"text":"Done."},
    ]});
    let factory = Arc::new(switching::SwitchFactory::new(vec![script.to_string()]));
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        tmp.path().to_owned(),
        tmp.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(tmp.path()).unwrap());
    let server = Server::new(factory, store, options);
    let conversation = server.hub.create(&server, None).await.unwrap();
    conversation
        .send("", "Change the schedules".into(), false)
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (snapshot, _) = conversation.watch();
            if let Some(result) =
                snapshot.agents[0]
                    .transcript
                    .iter()
                    .find_map(|entry| match &entry.kind {
                        Some(pb::__buffa::oneof::entry::Kind::ToolResult(r)) if r.id == "fx" => {
                            Some((**r).clone())
                        }
                        _ => None,
                    })
            {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("the script's result");
    (server, result)
}

fn schedules_of(result: &pb::ToolResult) -> Vec<pb::Schedule> {
    result
        .effects
        .iter()
        // A script's activity travels beside them.
        .filter_map(|any| any.unpack_if(pb::Schedule::TYPE_URL).unwrap())
        .collect()
}

/// A script that fails after changing a schedule still says what it changed.
#[tokio::test]
async fn a_failing_script_still_says_what_it_changed() {
    let tmp = tempfile::tempdir().unwrap();
    let (server, result) = script_result(&tmp, r#"
        import { schedule } from 'bruh';
        await schedule.create({name:'Kept', timing:{at:'2099-06-01T12:00:00+02:00'}, target:'new', message:'Remind me.'});
        await schedule.update({id:'missing'});
    "#).await;
    assert!(result.is_error, "{}", result.output);
    let changes = schedules_of(&result);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].name, "Kept");
    server.close().await;
}

/// What a script's schedule calls did, typed on its result, in call order:
/// every successful change, from → to for an update, nothing for reads or a
/// failed call, and past the limit a count. script_result starts no schedule
/// worker, so nothing runs.
#[tokio::test]
async fn a_scripts_schedule_changes_are_what_the_scheduler_stored() {
    let tmp = tempfile::tempdir().unwrap();
    let source = r#"
        import { schedule } from 'bruh';
        const far = '2099-06-01T12:00:00+02:00';
        const cron = await schedule.create({name:'Hourly', timing:{cron:'0 * * * *', timezone:'Europe/Berlin'}, target:'new', message:'Old text.'});
        await schedule.update({id:cron.id, name:'Quarterly', message:'New text.', timing:{cron:'*/15 * * * *', timezone:'UTC'}, target:{sessionId:'self'}});
        await schedule.update({id:cron.id, enabled:false});
        await schedule.update({id:cron.id, enabled:true});
        await schedule.update({id:cron.id});
        await schedule.get({id:cron.id});
        await schedule.list({});
        await schedule.runs({});
        let failed = false;
        try { await schedule.update({id:'missing'}); } catch { failed = true; }
        if (!failed) throw new Error('a missing schedule updated');
        const once = await schedule.create({name:'Once', timing:{at:far}, target:'new', message:'Remind me.'});
        await schedule.delete({id:once.id});
        for (let i = 0; i < 10; i++) await schedule.create({name:'Bulk ' + i, timing:{at:far}, target:'new', message:'x'});
        const listed = (await schedule.list({limit:50})).schedules.map((s) => s.id);
        return JSON.stringify({cron: cron.id, once: once.id, listed});
    "#;
    let (server, result) = script_result(&tmp, source).await;
    assert!(!result.is_error, "{}", result.output);
    let ids: Value = serde_json::from_str(&result.output).unwrap();
    // The deleted one-off is gone from storage; the cron is still there.
    let listed: Vec<&str> = ids["listed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    assert!(listed.contains(&ids["cron"].as_str().unwrap()));
    assert!(!listed.contains(&ids["once"].as_str().unwrap()));
    assert_eq!(listed.len(), 11);
    let changes = schedules_of(&result);
    use pb::__buffa::oneof::schedule::{Timing, previous::Timing as Was};
    use pb::schedule::{Action, Field, State, target::Kind};
    let at = |c: &pb::Schedule| c.next_at.as_option().map(|t| t.seconds);
    let summary: Vec<_> = changes
        .iter()
        .map(|c| (c.action.as_known().unwrap(), c.name.as_str()))
        .collect();
    let mut expected = vec![
        (Action::Created, "Hourly"),
        (Action::Updated, "Quarterly"),
        (Action::Paused, "Quarterly"),
        (Action::Resumed, "Quarterly"),
        (Action::Updated, "Quarterly"),
        (Action::Created, "Once"),
        (Action::Deleted, "Once"),
    ];
    let bulk: Vec<String> = (0..9).map(|i| format!("Bulk {i}")).collect();
    expected.extend(bulk.iter().map(|name| (Action::Created, name.as_str())));
    assert_eq!(summary, expected);
    // Seventeen changes: the last is counted, not shown.
    let rest: Value = serde_json::from_str(result.presentation_json.as_deref().unwrap()).unwrap();
    assert_eq!(rest["schedules_omitted"], 1);

    let [created, updated, paused, resumed, unchanged, once, deleted] = &changes[..7] else {
        unreachable!()
    };
    for change in [created, updated, paused, resumed, unchanged] {
        assert_eq!(change.id, ids["cron"].as_str().unwrap());
    }
    assert_eq!(
        created.target.as_option().unwrap().kind.as_known(),
        Some(Kind::New)
    );
    assert_eq!(created.upcoming.len(), 3);
    // The update: each field from → to, the old values distinct from the new.
    assert_eq!(
        updated.changed,
        [Field::Name, Field::Message, Field::Timing, Field::Target].map(buffa::EnumValue::from)
    );
    let was = updated.previous.as_option().expect("what it was");
    assert_eq!(
        (was.name.as_str(), was.message.as_str()),
        ("Hourly", "Old text.")
    );
    assert!(
        matches!(&was.timing, Some(Was::Cron(c)) if c.expression == "0 * * * *" && c.timezone == "Europe/Berlin")
    );
    assert_eq!(
        was.target.as_option().unwrap().kind.as_known(),
        Some(Kind::New)
    );
    assert_eq!(updated.message, "New text.");
    assert!(
        matches!(&updated.timing, Some(Timing::Cron(c)) if c.expression == "*/15 * * * *" && c.timezone == "UTC")
    );
    assert_eq!(
        updated.target.as_option().unwrap().kind.as_known(),
        Some(Kind::This)
    );
    let next = at(updated).unwrap();
    assert_eq!(next % 900, 0);
    let after: Vec<_> = updated.upcoming.iter().map(|t| t.seconds).collect();
    assert_eq!(after, [next + 900, next + 1800, next + 2700]);
    // Pause and resume.
    assert_eq!(
        (paused.state.as_known(), at(paused)),
        (Some(State::Paused), None)
    );
    assert!(paused.upcoming.is_empty() && paused.changed.is_empty());
    assert_eq!(resumed.state.as_known(), Some(State::Active));
    assert!(at(resumed).is_some());
    // An update that changed nothing says so.
    assert!(unchanged.changed.is_empty() && unchanged.previous.as_option().is_none());
    // A one-off keeps the time as given; deleting it leaves no runs.
    assert_eq!(once.id, ids["once"].as_str().unwrap());
    assert!(matches!(&once.timing, Some(Timing::At(at)) if at == "2099-06-01T12:00:00+02:00"));
    assert_eq!(at(once), Some(4_083_991_200));
    assert_eq!(deleted.id, once.id);
    assert!(matches!(&deleted.timing, Some(Timing::At(at)) if at == "2099-06-01T12:00:00+02:00"));
    assert_eq!((at(deleted), deleted.upcoming.len()), (None, 0));
    assert_eq!(deleted.message, "Remind me.");
    server.close().await;
}
