use super::NoSudo;
use crate::{Agents, Build, Create, Factory, Limits, ROOT};
use anyhow::Result;
use async_trait::async_trait;
use bruh_core::event::Event;
use bruh_core::gate::{GateDecision, ToolGate, ToolGateCall};
use bruh_core::mock::{Mock, Script};
use bruh_core::session::{Meta, SessionRecord, SessionWriter};
use bruh_core::tool::{Tool, ToolCtx, ToolOut};
use bruh_core::{Agent, Item, Registry};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Default)]
struct Gate {
    deny_bash: bool,
    calls: Arc<Mutex<Vec<ToolGateCall>>>,
}

#[async_trait]
impl ToolGate for Gate {
    async fn check(&self, call: &ToolGateCall) -> Result<GateDecision> {
        self.calls.lock().unwrap().push(call.clone());
        Ok(if self.deny_bash && call.name == "bash" {
            GateDecision::Deny {
                reason: "fixture denied bash".into(),
            }
        } else {
            GateDecision::Allow
        })
    }
}

struct Fixture {
    provider: Arc<Mock>,
    child_tools: Mutex<Option<Registry>>,
    gate: Gate,
}

#[async_trait]
impl Factory for Fixture {
    async fn build(&self, build: Build) -> Result<Agent> {
        *self.child_tools.lock().unwrap() = Some(build.tools.clone());
        let gate = self.gate.clone();
        Agent::new(
            self.provider.clone(),
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd,
            },
        )
        .with_system(build.preamble)
        .with_plugin("fixture_gate", |host| {
            host.tool_gate(gate);
            Ok(())
        })
    }

    fn create_journal(&self, _: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
        anyhow::bail!("fixture has no journals")
    }

    fn open_journal(&self, _: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        anyhow::bail!("fixture has no journals")
    }
}

struct Session {
    agents: Agents,
    factory: Arc<Fixture>,
    root: Agent,
    dir: tempfile::TempDir,
    events: tokio::sync::broadcast::Receiver<(String, Arc<Event>)>,
}

impl Session {
    fn new(source: &str, deny_bash: bool) -> Self {
        let provider = Arc::new(Mock::new(
            serde_json::from_value::<Script>(json!({"steps":[
                {"agent":"helper","calls":[{
                    "id":"child_script","name":"script",
                    "args":json!({"source":source}).to_string()
                }]},
                {"agent":"helper","text":"Done."}
            ]}))
            .unwrap(),
        ));
        let tools = Registry::new();
        let bash = Arc::new(bruh_core::tools::Bash::default());
        let mut definition = bash.definition();
        // Exercise the real child-factory NoSudo path without an elevation
        // backend or authentication program: ordinary processes stay real.
        definition.parameters["properties"]["sudo"] = json!({"type":"boolean"});
        tools.register(bash, definition).unwrap();
        let script = Arc::new(bruh_script::TypeScriptTool::default());
        tools.register(script.clone(), script.definition()).unwrap();
        let read = Arc::new(bruh_core::tools::Read::default());
        tools.register(read.clone(), read.definition()).unwrap();
        let edit = Arc::new(bruh_core::tools::Edit::default());
        tools.register(edit.clone(), edit.definition()).unwrap();
        let factory = Arc::new(Fixture {
            provider: provider.clone(),
            child_tools: Mutex::default(),
            gate: Gate {
                deny_bash,
                ..Gate::default()
            },
        });
        let agents = Agents::new(factory.clone(), tools.clone(), vec![], Limits::default());
        let dir = tempfile::tempdir().unwrap();
        let root = Agent::new(
            provider,
            tools,
            ToolCtx {
                cwd: dir.path().into(),
            },
        );
        agents.attach_root(root.inbox(), None);
        let events = agents.events();
        Self {
            agents,
            factory,
            root,
            dir,
            events,
        }
    }

    async fn create_child(&self, tools: Option<Vec<String>>) {
        self.agents
            .create(
                ROOT,
                Create {
                    name: "helper".into(),
                    provider: None,
                    model: None,
                    effort: None,
                    cwd: self.dir.path().into(),
                    computer: None,
                    tools,
                },
            )
            .await
            .unwrap();
    }

    fn child_tools(&self) -> Registry {
        self.factory.child_tools.lock().unwrap().clone().unwrap()
    }

    async fn run_child(&mut self) -> (Value, bool) {
        self.agents
            .send(ROOT, "helper", "run the fixture process")
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (name, event) = self.events.recv().await.unwrap();
                if name == "helper"
                    && let Event::Item(Item::ToolResult {
                        id,
                        output,
                        is_error,
                        ..
                    }) = event.as_ref()
                    && id == "child_script"
                {
                    // The scripts return JSON text.
                    break (
                        serde_json::from_str(output)
                            .unwrap_or_else(|_| Value::String(output.to_string())),
                        *is_error,
                    );
                }
            }
        })
        .await
        .expect("child script did not settle");
        self.agents.shutdown(Duration::from_secs(1)).await;
        // Keep the attached root alive until the child's owned work settles.
        let _ = self.root.inbox();
        result
    }
}

#[tokio::test]
async fn child_factory_preserves_structured_processes_but_removes_sudo() {
    let mut session = Session::new(
        "import {execFile,execFileSync} from 'node:child_process';\n\
         import {promisify} from 'node:util';\n\
         const run=promisify(execFile);\n\
         const result=await run('/bin/sh',['-c','printf out; printf err >&2']);\n\
         const cwd=execFileSync('/bin/pwd',[],{encoding:'utf8'}).trim();\n\
         export default JSON.stringify({stdout:result.stdout,stderr:result.stderr,cwd});",
        false,
    );
    session.create_child(None).await;
    let tools = session.child_tools();
    let bash_schema = tools
        .snapshot()
        .specs()
        .into_iter()
        .find(|spec| spec.name == "bash")
        .unwrap()
        .parameters;
    assert!(bash_schema["properties"].get("sudo").is_none());
    let bash = tools.snapshot().get("bash").unwrap();
    assert!(bash.process().is_some());
    let out = bash
        .run(
            json!({"command":"touch elevated", "sudo":true}),
            &ToolCtx {
                cwd: session.dir.path().into(),
            },
        )
        .await;
    let ToolOut::Done(done) = out else {
        panic!("sudo refusal must settle immediately");
    };
    assert!(done.is_error);
    assert!(done.text.contains("sudo is only available to the root"));
    assert!(!session.dir.path().join("elevated").exists());

    let (result, is_error) = session.run_child().await;
    assert!(!is_error, "{result}");
    let value = &result;
    assert_eq!(value["stdout"], "out");
    assert_eq!(value["stderr"], "err");
    assert_eq!(
        std::fs::canonicalize(value["cwd"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(session.dir.path()).unwrap()
    );
    let calls = session.factory.gate.calls.lock().unwrap();
    assert_eq!(calls.iter().filter(|call| call.name == "bash").count(), 2);
}

const TOUCH_SOURCE: &str = "import {execFile} from 'node:child_process';\n\
    import {promisify} from 'node:util';\n\
    try {await promisify(execFile)('/bin/sh',['-c','touch spawned']);\n\
         exportResult={spawned:true};}\n\
    catch(error){exportResult={code:error.code,permission:error.permission,message:error.message};}\n\
    export default JSON.stringify(exportResult);";

#[tokio::test]
async fn child_without_bash_cannot_spawn_structured_processes() {
    let source = format!("let exportResult;\n{TOUCH_SOURCE}");
    let mut session = Session::new(&source, false);
    session.create_child(Some(vec!["script".into()])).await;
    assert!(session.child_tools().snapshot().get("bash").is_none());
    let (result, is_error) = session.run_child().await;
    assert!(
        !is_error,
        "caught refusal must be usable by the guest: {result}"
    );
    let value = &result;
    assert_eq!(value["code"], "ERR_ACCESS_DENIED");
    assert_eq!(value["permission"], "ChildProcess");
    assert!(value["message"].as_str().unwrap().contains("bash tool"));
    assert!(!session.dir.path().join("spawned").exists());
    assert!(
        session
            .factory
            .gate
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|call| call.name != "bash")
    );
}

#[tokio::test]
async fn child_structured_processes_remain_gated_before_spawn() {
    let source = format!("let exportResult;\n{TOUCH_SOURCE}");
    let mut session = Session::new(&source, true);
    session.create_child(None).await;
    let (result, is_error) = session.run_child().await;
    assert!(
        !is_error,
        "caught refusal must be usable by the guest: {result}"
    );
    let value = &result;
    assert_eq!(value["code"], "ERR_ACCESS_DENIED");
    assert_eq!(value["permission"], "ChildProcess");
    assert!(
        value["message"]
            .as_str()
            .unwrap()
            .contains("fixture denied bash")
    );
    assert!(!session.dir.path().join("spawned").exists());
    let calls = session.factory.gate.calls.lock().unwrap();
    let bash: Vec<_> = calls.iter().filter(|call| call.name == "bash").collect();
    assert_eq!(bash.len(), 1);
    let args: Value = serde_json::from_str(&bash[0].args).unwrap();
    assert!(args["command"].as_str().unwrap().contains("touch spawned"));
    assert_eq!(bash[0].project_dir, session.dir.path());
    let outer = calls.iter().find(|call| call.name == "script").unwrap();
    assert_eq!(bash[0].user_request, outer.user_request);
}

#[tokio::test]
async fn child_script_reads_raw_json_and_edits_exact_original_bytes() {
    let source = r#"
import {tools} from 'bruh';
const original=await tools.read({path:'data.json'});
if(!('read' in original) || original.read.truncated) throw new Error('incomplete file');
// JSON rejects BOM; remove it only from the parse copy, not the edit's old text.
const parsed=JSON.parse(original.text.replace(/^\uFEFF/,''));
if(parsed.enabled !== false || parsed.label !== 'keep') throw new Error('wrong fixture');
const updated=original.text.replace('"enabled": false','"enabled": true');
const edit=await tools.edit({path:'data.json',old:original.text,new:updated});
const after=await tools.read({path:'data.json'});
if(!('read' in after) || after.read.truncated) throw new Error('reread failed');
const reparsed=JSON.parse(after.text.replace(/^\uFEFF/,''));
const described=tools.describe('read',{format:'schema'});
export default JSON.stringify({
    original:original.text,after:after.text,enabled:reparsed.enabled,label:reparsed.label,
    editIsText:typeof edit === 'string',readHasError:'is_error' in after,
    beforeRead:original.read,afterRead:after.read,
    schema:described.output_schema,declaration:tools.describe('read').declaration
});
"#;
    for body in [
        "\u{feff}{\r\n  \"enabled\": false,\n  \"label\": \"keep\"\r\n}",
        "{\r\n  \"enabled\": false,\n  \"label\": \"keep\"\r\n}\r\n",
        "{\n  \"enabled\": false,\n  \"label\": \"keep\"\n}\n",
    ] {
        let mut session = Session::new(source, false);
        std::fs::write(session.dir.path().join("data.json"), body).unwrap();
        session
            .create_child(Some(vec!["script".into(), "read".into(), "edit".into()]))
            .await;
        let expected_schema = session
            .child_tools()
            .snapshot()
            .output_schema("read")
            .unwrap();
        let (result, is_error) = session.run_child().await;
        assert!(!is_error, "{result}");
        let value = &result;
        let expected = body.replace("\"enabled\": false", "\"enabled\": true");
        assert_eq!(value["original"], body);
        assert_eq!(value["after"], expected);
        assert_eq!(value["enabled"], true);
        assert_eq!(value["label"], "keep");
        assert_eq!(value["editIsText"], true);
        assert_eq!(value["readHasError"], false);
        assert_eq!(value["beforeRead"]["truncated"], false);
        assert_eq!(value["beforeRead"]["file_bytes"], body.len());
        assert_eq!(value["afterRead"]["truncated"], false);
        assert_eq!(value["afterRead"]["file_bytes"], expected.len());
        assert_eq!(value["afterRead"]["start_byte"], 0);
        assert_eq!(value["afterRead"]["end_byte"], expected.len());
        assert_eq!(value["afterRead"]["selected_end_byte"], expected.len());
        assert_eq!(value["schema"], expected_schema);
        let declaration = value["declaration"].as_str().unwrap();
        assert!(declaration.contains("Promise<"), "{declaration}");
        assert!(
            declaration.contains(" | "),
            "read output must retain the schema union: {declaration}"
        );
        assert!(declaration.contains("\"read\""), "{declaration}");
        assert!(declaration.contains("\"truncated\""), "{declaration}");
        assert_eq!(
            std::fs::read(session.dir.path().join("data.json")).unwrap(),
            expected.as_bytes()
        );
        let calls = session.factory.gate.calls.lock().unwrap();
        assert_eq!(calls.iter().filter(|call| call.name == "read").count(), 2);
        assert_eq!(calls.iter().filter(|call| call.name == "edit").count(), 1);
        assert!(calls.iter().all(|call| call.name != "bash"));
    }
}

#[tokio::test]
async fn child_script_catches_missing_reads_and_guards_edits_on_truncation() {
    let source = r#"
import {tools} from 'bruh';
let missingText=null;
try { await tools.read({path:'missing.json'}); } catch (error) { missingText=error.message; }
const bounded=await tools.read({path:'large.txt'});
if(!('read' in bounded)) throw new Error('large read failed');
let writes=0;
if(!bounded.read.truncated) {
    await tools.edit({path:'large.txt',old:bounded.text,new:'unsafe rewrite'});
    writes++;
}
export default JSON.stringify({
    missingText,read:bounded.read,returnedBytes:bounded.text.length,writes
});
"#;
    let mut session = Session::new(source, false);
    let cap = bruh_core::tools::DEFAULT_READ_MAX_BYTES;
    let body = "x".repeat(cap + 1);
    std::fs::write(session.dir.path().join("large.txt"), &body).unwrap();
    session
        .create_child(Some(vec!["script".into(), "read".into(), "edit".into()]))
        .await;
    let (result, is_error) = session.run_child().await;
    assert!(
        !is_error,
        "a caught read failure must not fail the script: {result}"
    );
    let value = &result;
    assert!(
        value["missingText"]
            .as_str()
            .unwrap()
            .contains("missing.json"),
        "{value}"
    );
    assert_eq!(value["read"]["truncated"], true);
    assert_eq!(value["read"]["file_bytes"], cap + 1);
    assert_eq!(value["read"]["end_byte"], cap);
    assert_eq!(value["read"]["selected_end_byte"], cap + 1);
    assert_eq!(value["returnedBytes"], cap);
    assert_eq!(value["writes"], 0);
    assert_eq!(
        std::fs::read(session.dir.path().join("large.txt")).unwrap(),
        body.as_bytes()
    );
    assert!(!session.dir.path().join("missing.json").exists());
    let calls = session.factory.gate.calls.lock().unwrap();
    assert_eq!(calls.iter().filter(|call| call.name == "read").count(), 2);
    assert!(
        calls
            .iter()
            .all(|call| call.name != "edit" && call.name != "bash")
    );
}

struct Restricted;

#[async_trait]
impl bruh_core::execution::Coordinator for Restricted {
    async fn execute(
        &self,
        _: Value,
        _: Arc<dyn bruh_core::execution::Host>,
    ) -> std::result::Result<Value, String> {
        unreachable!("NoSudo must not grant a coordinator capability")
    }
}

#[async_trait]
impl Tool for Restricted {
    fn effect(&self) -> bruh_core::tool::Effect {
        bruh_core::tool::Effect::Idempotent
    }
    fn supports_nested(&self) -> bool {
        false
    }
    fn output_schema(&self) -> Option<Value> {
        Some(json!({"type":"string"}))
    }
    fn coordinator(&self) -> Option<&dyn bruh_core::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!("capability inspection must not execute the tool")
    }
}

#[test]
fn no_sudo_preserves_output_contract_and_nested_restrictions_without_granting_coordinator() {
    let inner = Arc::new(Restricted);
    let wrapped = NoSudo(inner.clone());
    assert_eq!(wrapped.output_schema(), inner.output_schema());
    assert_eq!(wrapped.effect(), bruh_core::tool::Effect::Idempotent);
    assert!(!wrapped.supports_nested());
    assert!(wrapped.process().is_none());
    assert!(wrapped.coordinator().is_none());
}

#[test]
fn no_sudo_forwards_the_attachment() {
    bruh_core::mock::assert_forwards_the_attachment(&NoSudo(Arc::new(bruh_core::mock::Attached)));
}
