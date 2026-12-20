#![cfg(unix)]

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use bruh_core::{
    Item, Role,
    item::MessageOrigin,
    session::{Loaded, SessionRecord},
};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, process::Child};

struct Owner {
    child: Child,
    journal: PathBuf,
}

impl Owner {
    async fn start(home: &Path, name: &str, steps: Value) -> Self {
        let fixture = home.join(format!("{name}-provider.json"));
        std::fs::write(&fixture, json!({"steps":steps}).to_string()).unwrap();
        let cwd = home.join(name);
        std::fs::create_dir_all(&cwd).unwrap();
        let journal = home.join(format!(".bruh/sessions/{name}.jsonl"));
        let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
            .args([
                "--plain",
                "--provider",
                "mock/default",
                "--no-context-files",
                "--no-browser",
                "--no-desktop",
                "--no-skills",
                "--storage",
                "sqlite-jsonl",
                "--session",
            ])
            .arg(&journal)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env(bruh_core::mock::SCRIPT_ENV, &fixture)
            .env_remove("XDG_RUNTIME_DIR")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut owner = Self { child, journal };
        let directory =
            bruh_web::session_messaging::Directory::new(home.join(".bruh/sessions")).unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                assert!(
                    owner.child.try_wait().unwrap().is_none(),
                    "{name} exited before publishing its messaging owner"
                );
                if directory
                    .owners()
                    .unwrap()
                    .iter()
                    .any(|entry| entry.identity.session.as_ref() == Some(&owner.journal))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("CLI did not publish its live messaging owner");
        owner
    }

    async fn stop(mut self) {
        drop(self.child.stdin.take());
        let output = tokio::time::timeout(Duration::from_secs(20), self.child.wait_with_output())
            .await
            .expect("CLI did not shut down after stdin closed")
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn script(id: &str, source: &str) -> Value {
    json!({"calls":[{"id":id,"name":"script","args":json!({"source":source}).to_string()}]})
}

async fn committed(path: &Path, predicate: impl Fn(&Loaded) -> bool) -> Loaded {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(loaded) = bruh_session_store::load(path)
                && predicate(&loaded)
            {
                return loaded;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected journal evidence was not committed: {}",
            path.display()
        )
    })
}

fn answered(loaded: &Loaded, answer: &str) -> bool {
    loaded.items.iter().any(
        |item| matches!(item, Item::Message { role: Role::Assistant, text, .. } if text == answer),
    )
}

fn result(loaded: &Loaded, call: &str) -> Value {
    let (output, is_error) = loaded
        .items
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } if id == call => Some((output, is_error)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing actual ToolResult for {call}"));
    assert!(!is_error, "{call}: {output}");
    serde_json::from_str(output).unwrap()
}

#[tokio::test]
async fn real_child_does_not_inherit_its_live_roots_native_messaging_grant() {
    let home = tempfile::Builder::new()
        .prefix("bm-child-")
        .tempdir()
        .unwrap();
    let mut target = Owner::start(
        home.path(),
        "target",
        json!([
            {"text":"root waited answer"},
            {"text":"root asked answer"}
        ]),
    )
    .await;
    let root_source = r#"
        const names = ['sessions.send', 'sessions.ask', 'sessions.wait'];
        const granted = names.map(name => tools.describe(name, {format:'schema'}));
        if (granted.some((op, index) => !op || op.name !== names[index] || !op.input_schema)) {
            throw new Error('persistent root has no native messaging grant');
        }
        const page = await sessions.search({project:TARGET_PROJECT,limit:10});
        if (page.sessions.length !== 1) throw new Error('expected one authorized fixture target');
        const target = page.sessions[0];
        const receipt = await sessions.send({id:target.id,message:'authorized root send',request:true});
        const waited = await sessions.wait({requestId:receipt.requestId});
        if (waited.text !== 'root waited answer') throw new Error('root wait did not correlate');
        const asked = await sessions.ask({id:target.id,message:'authorized root ask'});
        if (asked.text !== 'root asked answer') throw new Error('root ask did not correlate');
        await tools.write({path:'root-authority.json',content:JSON.stringify({id:target.id,requestId:receipt.requestId})});
        const child = await agents.spawn({name:'messaging-child',task:'check the child messaging boundary',wait:true});
        if (child !== 'child messaging checked') throw new Error('actual child did not answer');
        const live = await agents.list({});
        if (!live.includes('messaging-child — ')) throw new Error('child was retired before assertions');
        return JSON.stringify({granted:granted.map(op => op.name),receipt,waited,asked,child,live});
    "#
    .replace("TARGET_PROJECT", &json!(home.path().join("target")).to_string());
    let child_source = r#"
        const authority = JSON.parse((await tools.read({path:'root-authority.json'})).text);
        const calls = [
            ['sessions.send', {id:authority.id,message:'forbidden child send',request:true}],
            ['sessions.ask', {id:authority.id,message:'forbidden child ask'}],
            ['sessions.wait', {requestId:authority.requestId}]
        ];
        const denied = [];
        for (const [name, args] of calls) {
            const advertised = tools.describe(name, {format:'schema'});
            let error = null;
            try { await tools.call(name, args); } catch (failure) { error = failure.message; }
            denied.push({name,advertised,error});
        }
        for (const row of denied) {
            if (row.advertised !== null) throw new Error('child inherited ' + row.name);
            if (!row.error || !row.error.startsWith("unknown tool '" + row.name + "'")) {
                throw new Error('expected missing-operation denial for ' + row.name + ': ' + row.error);
            }
        }
        return JSON.stringify(denied);
    "#;
    let mut child_step = script("child-messaging", child_source);
    child_step["agent"] = json!("messaging-child");
    let mut root = Owner::start(
        home.path(),
        "root",
        json!([
            script("root-messaging", &root_source),
            {"text":"root messaging checked"},
            child_step,
            {"agent":"messaging-child","text":"child messaging checked"}
        ]),
    )
    .await;
    root.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"exercise real child grant boundary\n")
        .await
        .unwrap();
    let root_journal = committed(&root.journal, |loaded| {
        answered(loaded, "root messaging checked")
    })
    .await;
    let root_result = result(&root_journal, "root-messaging");
    assert_eq!(
        root_result["granted"],
        json!(["sessions.send", "sessions.ask", "sessions.wait"])
    );
    assert_eq!(root_result["waited"]["text"], "root waited answer");
    assert_eq!(root_result["asked"]["text"], "root asked answer");
    assert_eq!(root_result["child"], "child messaging checked");
    let manifest: Vec<bruh_agents::Spec> = serde_json::from_slice(
        &std::fs::read(home.path().join(".bruh/sessions/agents/root/agents.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest.len(), 1);
    assert_eq!(manifest[0].name, "messaging-child");
    assert_eq!(manifest[0].parent, "root");
    assert!(!manifest[0].deleted);
    let child_path = manifest[0].journal.as_ref().unwrap();
    let child_journal = committed(child_path, |loaded| {
        answered(loaded, "child messaging checked")
    })
    .await;
    let denied = result(&child_journal, "child-messaging");
    let denied = denied.as_array().unwrap();
    assert_eq!(denied.len(), 3);
    for (row, name) in denied
        .iter()
        .zip(["sessions.send", "sessions.ask", "sessions.wait"])
    {
        assert_eq!(row["name"], name);
        assert_eq!(row["advertised"], Value::Null);
        assert!(
            row["error"]
                .as_str()
                .unwrap()
                .starts_with(&format!("unknown tool '{name}'")),
            "{row}"
        );
    }
    assert!(root_journal.records.iter().any(|record| matches!(record,
        SessionRecord::Execution(trace) if trace.call_id == "root-messaging"
            && trace.calls.iter().any(|call| call.name == "agents.spawn" && !call.is_error))));
    let target_journal = committed(&target.journal, |loaded| {
        answered(loaded, "root asked answer")
    })
    .await;
    let delivered: Vec<_> = target_journal
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Message {
                role: Role::User,
                origin: Some(MessageOrigin::Agent),
                text,
                ..
            } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(
        delivered.len(),
        2,
        "unexpected recipient effects: {delivered:?}"
    );
    assert!(delivered[0].contains("authorized root send"));
    assert!(delivered[1].contains("authorized root ask"));
    assert!(
        delivered
            .iter()
            .all(|text| !text.contains("forbidden child"))
    );
    let ledger = home.path().join(".bruh/sessions/.messaging/ledger");
    assert_eq!(
        std::fs::read_dir(&ledger)
            .unwrap()
            .filter(|entry| entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "json"))
            .count(),
        2
    );
    let entry: Value = serde_json::from_slice(
        &std::fs::read(ledger.join(format!(
            "{}.json",
            root_result["receipt"]["requestId"].as_str().unwrap()
        )))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(entry["envelope"]["source"]["agent"], "root");
    assert_eq!(
        entry["envelope"]["source"]["identity"]["session"],
        json!(root.journal)
    );
    assert_eq!(entry["outcome"]["text"], "root waited answer");
    assert!(root.child.try_wait().unwrap().is_none());
    assert!(target.child.try_wait().unwrap().is_none());
    root.stop().await;
    target.stop().await;
}
