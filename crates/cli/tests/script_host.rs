//! Shipped frontend + interpreter + native tools + durable journal, entirely offline.
use std::{path::Path, process::Stdio, time::Duration};

use bruh_core::{
    Item,
    session::Loaded,
    session_store::{SessionQuery, SessionStore},
};
use bruh_session_store::LocalStore;
use serde_json::{Value, json};

async fn run(home: &Path, source: &str, extra: &[&str]) -> (String, Loaded) {
    let fixture = home.join("provider.json");
    std::fs::write(&fixture, json!({"steps":[
        {"calls":[{"id":"script-1","name":"script","args":json!({"source":source}).to_string()}]},
        {"text":"script finished"}
    ]}).to_string()).unwrap();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--storage",
            "sqlite-jsonl",
        ])
        .args(extra)
        .args(["-p", "exercise TypeScript"])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env(bruh_core::mock::SCRIPT_ENV, &fixture)
        .env_remove("BRUH_FIREFOX_PROFILE")
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("script frontend timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("script finished"), "{text}");
    let store = LocalStore::new(&home.join(".bruh")).unwrap();
    let page = store.list(&SessionQuery::default()).unwrap();
    assert_eq!(page.sessions.len(), 1);
    let journal = std::fs::read_to_string(&page.sessions[0].path).unwrap();
    let header: Value = serde_json::from_str(journal.lines().next().unwrap()).unwrap();
    assert_eq!(
        header["meta"]["provider"],
        json!({"type":"mock","name":"default"})
    );
    (text, store.load(&page.sessions[0].path).unwrap())
}

fn result(loaded: &Loaded) -> (String, bool) {
    loaded
        .items
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } if id == "script-1" => Some((output.to_string(), *is_error)),
            _ => None,
        })
        .expect("script result in durable provider conversation")
}

#[tokio::test]
async fn native_chaining_exports_only_selected_value_and_audits_intermediates() {
    let home = tempfile::tempdir().unwrap();
    let (_, loaded) = run(home.path(), r#"
        import { tools } from 'bruh';
        // Values, not envelopes; a failure would throw and fail the script.
        await tools.write({path:'note.txt', content:'intermediate-only-sentinel'});
        const read = await tools.read({path:'note.txt'});
        if (!read.text.includes('intermediate-only-sentinel')) throw new Error('read failed');
        const shell = await tools.bash({command:'printf native-shell-ok'});
        if (shell.exitCode !== 0 || shell.stdout !== 'native-shell-ok') throw new Error('bash failed');
        console.log('selected log');
        export default {ok:true};
    "#, &[]).await;
    let (text, is_error) = result(&loaded);
    assert!(!is_error, "{text}");
    // Console output, then the result as the model reads it.
    assert_eq!(text, "selected log\nok: true");
    assert!(
        !text.contains("intermediate-only-sentinel"),
        "nested output leaked: {text}"
    );
    assert!(
        !text.contains("native-shell-ok"),
        "nested output leaked: {text}"
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("note.txt")).unwrap(),
        "intermediate-only-sentinel"
    );
    let traces: Vec<_> = loaded
        .records
        .iter()
        .filter_map(|record| match record {
            bruh_core::session::SessionRecord::Execution(trace) => Some(trace),
            _ => None,
        })
        .collect();
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].call_id, "script-1");
    assert_eq!(
        traces[0]
            .calls
            .iter()
            .map(|call| call.name.as_str())
            .collect::<Vec<_>>(),
        ["write", "read", "bash"]
    );
    assert!(traces[0].calls.iter().all(|call| !call.is_error));
}

/// A model copies text out of a returned object into `edit`: the old text it
/// copies from the rendered result must be the file's bytes, indentation
/// included, however deeply the text was nested.
#[tokio::test]
async fn text_copied_from_a_nested_result_matches_in_edit() {
    let source = "impl Shape {\n    fn area(&self) -> f64 {\n        match self {\n\t\t\tShape::Circle(r) => 3.14 * r * r,\n        }\n    }\n}\n";
    let reading = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(reading.path().join("src/deep")).unwrap();
    std::fs::write(reading.path().join("src/deep/shape.rs"), source).unwrap();
    let (_, loaded) = run(
        reading.path(),
        r#"
        const text = await read.text('src/deep/shape.rs');
        return {files: {'src/deep/shape.rs': {text}}};
    "#,
        &[],
    )
    .await;
    let (shown, is_error) = result(&loaded);
    assert!(!is_error, "{shown}");
    // The lines a model would copy: the body of the match, as shown.
    let lines: Vec<&str> = shown.lines().collect();
    let first = lines
        .iter()
        .position(|line| line.contains("match self"))
        .expect(&shown);
    let old = format!("{}\n{}\n", lines[first], lines[first + 1]);
    assert!(
        source.contains(&old),
        "{old:?} is not in the file:\n{shown}"
    );

    let editing = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(editing.path().join("src/deep")).unwrap();
    std::fs::write(editing.path().join("src/deep/shape.rs"), source).unwrap();
    let new = old.replace("3.14", "std::f64::consts::PI");
    let (_, loaded) = run(
        editing.path(),
        &format!(
            "await edit('src/deep/shape.rs', {}, {}); return 'edited';",
            json!(old),
            json!(new)
        ),
        &[],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(!is_error, "{text}");
    assert_eq!(
        std::fs::read_to_string(editing.path().join("src/deep/shape.rs")).unwrap(),
        source.replace(&old, &new)
    );
}

#[tokio::test]
async fn only_script_cannot_recover_filtered_native_capabilities() {
    let home = tempfile::tempdir().unwrap();
    let (_, loaded) = run(
        home.path(),
        r#"
        import {tools} from 'bruh';
        if (tools.describe('bash') !== null) throw new Error('filtered tool advertised');
        await tools.call('bash', {command:'touch forbidden'});
        export default 'unexpected';
    "#,
        &["--only", "script"],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(is_error, "{text}");
    assert!(!home.path().join("forbidden").exists());
}

#[tokio::test]
async fn schema_validation_rejects_before_native_effects() {
    let home = tempfile::tempdir().unwrap();
    let (_, loaded) = run(
        home.path(),
        r#"
        import {tools} from 'bruh';
        await tools.call('write', {path:'forbidden', content:42});
        export default 'unexpected';
    "#,
        &[],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(is_error, "{text}");
    assert!(!home.path().join("forbidden").exists());
}

#[tokio::test]
async fn effects_before_guest_failure_are_retained_without_replay() {
    let home = tempfile::tempdir().unwrap();
    let (_, loaded) = run(
        home.path(),
        r#"
        import {tools} from 'bruh';
        await tools.bash({command:'printf once >> effects.txt'});
        throw new Error('intentional guest failure');
    "#,
        &[],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(
        is_error && text.contains("intentional guest failure"),
        "{text}"
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("effects.txt")).unwrap(),
        "once"
    );
    assert!(loaded.records.iter().any(|record| matches!(record,
        bruh_core::session::SessionRecord::Execution(trace) if trace.calls.len() == 1 && trace.calls[0].name == "bash")));
}

#[tokio::test]
async fn harness_discovery_and_scoped_session_read_work_in_real_frontend() {
    let home = tempfile::tempdir().unwrap();
    let (_, loaded) = run(
        home.path(),
        r#"
        import {tools, models, sessions, self} from 'bruh';
        const me = await self.inspect({});
        const catalog = await models.list({provider:{type:'mock',name:'default'}});
        if (!catalog.models.length) throw new Error('missing mock models');
        const page = await sessions.search({limit:10});
        if (!page.sessions.length) throw new Error('missing scoped session');
        const history = await sessions.read({id:page.sessions[0].id,limit:10});
        let denied = false;
        try { await sessions.read({id:'/etc/passwd'}); } catch { denied = true; }
        if (!denied) throw new Error('path read accepted');
        export default JSON.stringify({
            generation:me.generation, items:history.items.length, denied,
            providers:{settings:me.settings.provider, catalog:catalog.models[0].provider, session:page.sessions[0].provider}
        });
    "#,
        &[],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["denied"], true, "{text}");
    for source in ["settings", "catalog", "session"] {
        assert_eq!(
            value["providers"][source],
            json!({"type":"mock","name":"default"}),
            "{source}: {text}"
        );
    }
}

#[tokio::test]
async fn configured_named_provider_instances_remain_distinct_in_model_discovery() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".bruh")).unwrap();
    // The Google AI Ultra roster is local, so listing it needs no sign-in or
    // network. Disable the HTTP-backed provider kinds.
    std::fs::write(
        home.path().join(".bruh/config.yaml"),
        "providers:\n  anthropic: {}\n  codex: {}\n  claude-code-sdk: {}\n  kimi-code: {}\n  openai-compat: {}\n  gemini: {}\n  deepseek: {}\n  google-ai-ultra:\n    personal: {}\n    work:\n      model: gemini-4-carbon\n",
    )
    .unwrap();
    let (_, loaded) = run(
        home.path(),
        r#"
        const all = await models.list({limit:100});
        const work = await models.list({provider:{type:'google-ai-ultra',name:'work'}});
        const search = await models.search({query:'work'});
        const missing = await models.list({provider:{type:'google-ai-ultra',name:'missing'}});
        // The flattened selector models write is the same instance.
        const flattened = await tools.call('models.list', {provider:'google-ai-ultra/work'});
        return JSON.stringify({all, work, search, missing, flattened});
    "#,
        &[],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    let mut providers: Vec<_> = value["all"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["provider"].clone())
        .collect();
    providers.dedup();
    assert_eq!(
        providers,
        [
            json!({"type":"google-ai-ultra","name":"personal"}),
            json!({"type":"google-ai-ultra","name":"work"}),
            json!({"type":"mock","name":"default"}),
        ],
        "{text}"
    );
    let work = value["work"]["models"].as_array().unwrap();
    assert!(!work.is_empty(), "{text}");
    assert!(
        work.iter()
            .all(|model| model["provider"] == json!({"type":"google-ai-ultra","name":"work"})),
        "{text}"
    );
    // Each instance keeps its own default model first.
    assert_eq!(work[0]["model"], "gemini-4-carbon");
    assert_ne!(value["all"]["models"][0]["model"], "gemini-4-carbon");
    assert_eq!(value["search"], value["work"], "{text}");
    assert_eq!(value["missing"]["models"], json!([]), "{text}");
    assert_eq!(value["flattened"], value["work"], "{text}");
}

#[tokio::test]
async fn node_child_process_replaces_shell_glue_in_the_shipped_frontend() {
    let home = tempfile::tempdir().unwrap();
    let (_, loaded) = run(
        home.path(),
        r#"
        import { exec, execFile, execFileSync, execSync } from 'node:child_process';
        import { promisify } from 'node:util';
        const run = promisify(execFile);
        const sh = promisify(exec);
        execFileSync('git', ['init', '-q', 'repo']);
        execSync('cat > repo/tracked.txt', { input: 'from stdin\n' });
        const { stdout } = await run('git', ['status', '--short'], { cwd: 'repo' });
        let failed: any;
        try { await sh('printf partial; printf oops >&2; exit 3'); } catch (error) { failed = error; }
        const lines = execSync('printf "a 1\nb 2\nc 3\n" | awk \'{ print $2 }\'', { encoding: 'utf8' });
        export default JSON.stringify({
            status: stdout.trim(),
            failed: { code: failed.code, stdout: failed.stdout, stderr: failed.stderr, message: failed.message },
            sum: lines.trim().split('\n').map(Number).reduce((a: number, b: number) => a + b, 0),
        });
    "#,
        &[],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        value,
        json!({
            "status": "?? tracked.txt",
            "failed": {
                "code": 3, "stdout": "partial", "stderr": "oops",
                "message": "Command failed: printf partial; printf oops >&2; exit 3\noops",
            },
            "sum": 6,
        })
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("repo/tracked.txt")).unwrap(),
        "from stdin\n"
    );
    let trace = loaded
        .records
        .iter()
        .find_map(|record| match record {
            bruh_core::session::SessionRecord::Execution(trace) => Some(trace),
            _ => None,
        })
        .expect("execution audit");
    assert_eq!(
        trace
            .calls
            .iter()
            .map(|call| call.name.as_str())
            .collect::<Vec<_>>(),
        [
            "child_process.execFileSync",
            "child_process.execSync",
            "child_process.execFile",
            "child_process.exec",
            "child_process.execSync",
        ]
    );
    assert!(
        trace.calls[0].arguments.contains("git init -q repo"),
        "{:?}",
        trace.calls[0]
    );
    assert!(
        trace.calls[2]
            .arguments
            .contains("cd repo && git status --short"),
        "{:?}",
        trace.calls[2]
    );
    assert!(trace.calls[3].is_error && trace.calls[3].result.contains(r#""status":3"#));
}

/// Node's fs in the shipped frontend reaches the session's own read and write
/// tools (through computer routing), relative to its working directory.
#[tokio::test]
async fn node_fs_uses_the_agents_read_and_write_tools() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("src")).unwrap();
    std::fs::write(home.path().join("src/a.ts"), "oldName").unwrap();
    let (_, loaded) = run(
        home.path(),
        r#"
        import { globSync, readFileSync, writeFileSync, mkdirSync } from 'node:fs';
        const changed = [];
        for (const f of globSync('src/**/*.ts')) {
            writeFileSync(f, readFileSync(f, 'utf8').replaceAll('oldName', 'newName'));
            changed.push(f);
        }
        mkdirSync('out/deep', { recursive: true });
        writeFileSync('out/deep/report.txt', changed.join(','));
        return JSON.stringify({ changed, cwd: process.cwd() });
    "#,
        &[],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["changed"], json!(["src/a.ts"]));
    assert_eq!(
        std::fs::canonicalize(value["cwd"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(home.path()).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("src/a.ts")).unwrap(),
        "newName"
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("out/deep/report.txt")).unwrap(),
        "src/a.ts"
    );
    let trace = loaded
        .records
        .iter()
        .find_map(|record| match record {
            bruh_core::session::SessionRecord::Execution(trace) => Some(trace),
            _ => None,
        })
        .unwrap();
    assert!(
        trace.calls.iter().any(|call| call.name == "fs.open"),
        "{:?}",
        trace.calls
    );
    // What the user sees: one diff per changed file, not fs rows only.
    let Some(bruh_core::tool::ToolPresentation::CodeExecution(report)) = &trace.presentation else {
        panic!(
            "a script result is a code execution: {:?}",
            trace.presentation
        );
    };
    let files: Vec<_> = report
        .files
        .iter()
        .map(|diff| (diff.path.as_deref().unwrap(), diff.added, diff.removed))
        .collect();
    assert_eq!(files, [("out/deep/report.txt", 1, 0), ("src/a.ts", 1, 1)]);
}

/// Without the write tool, writing is refused and nothing changes; reading
/// still works.
#[tokio::test]
async fn node_fs_writes_need_the_agents_write_tool() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("kept.txt"), "original").unwrap();
    let (_, loaded) = run(
        home.path(),
        r#"
        import { readFileSync, writeFileSync } from 'node:fs';
        const read = readFileSync('kept.txt', 'utf8');
        let refused;
        try { writeFileSync('kept.txt', 'changed'); } catch (error: any) { refused = [error.code, error.permission]; }
        return JSON.stringify({ read, refused });
    "#,
        &["--only", "script,read"],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        value,
        json!({"read": "original", "refused": ["ERR_ACCESS_DENIED", "FileSystemWrite"]})
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("kept.txt")).unwrap(),
        "original"
    );
}

#[tokio::test]
async fn child_processes_need_the_agents_bash_permission() {
    let home = tempfile::tempdir().unwrap();
    let (_, loaded) = run(
        home.path(),
        r#"
        import { execSync } from 'node:child_process';
        let code = 'ran';
        try { execSync('touch forbidden'); } catch (error: any) { code = error.code; }
        export default code;
    "#,
        &["--only", "script"],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(!is_error, "{text}");
    assert_eq!(text, "ERR_ACCESS_DENIED");
    assert!(!home.path().join("forbidden").exists());
}

/// A stdio MCP server in `sh`: initialize, list one tool, answer every call.
#[cfg(unix)]
const DEMO_MCP: &str = r#"
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"echo","description":"Echoes a greeting.","inputSchema":{"type":"object"}}]}}'
while read call; do
  id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"hello from MCP\"}],\"isError\":false}}"
done
"#;

/// Run the shipped frontend against [`DEMO_MCP`], with `featureflags` as given,
/// and return each tool call's durable result.
#[cfg(unix)]
async fn run_with_demo_mcp(
    featureflags: Value,
    calls: Value,
) -> std::collections::BTreeMap<String, (String, bool)> {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    std::fs::create_dir_all(home.join(".bruh")).unwrap();
    std::fs::write(
        home.join(".bruh/config.yaml"),
        // YAML is a superset of JSON.
        json!({
            "version": 1,
            // The flag decides what standard mode exposes directly; script
            // mode exposes nothing but `script` either way.
            "tools": {"mode": "standard"},
            "featureflags": featureflags,
            "mcp": {"demo": {"stdio": {"command": "/bin/sh", "args": ["-c", DEMO_MCP]}}},
        })
        .to_string(),
    )
    .unwrap();
    let fixture = home.join("provider.json");
    let mut steps: Vec<Value> = calls
        .as_array()
        .unwrap()
        .iter()
        .map(|call| json!({"calls":[call]}))
        .collect();
    steps.push(json!({"text":"done"}));
    std::fs::write(&fixture, json!({ "steps": steps }).to_string()).unwrap();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--storage",
            "sqlite-jsonl",
            "-p",
            "call the demo server",
        ])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env(bruh_core::mock::SCRIPT_ENV, &fixture)
        .env_remove("BRUH_FIREFOX_PROFILE")
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("frontend timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let store = LocalStore::new(&home.join(".bruh")).unwrap();
    let page = store.list(&SessionQuery::default()).unwrap();
    let loaded = store.load(&page.sessions[0].path).unwrap();
    loaded
        .items
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } => Some((id.clone(), (output.to_string(), *is_error))),
            _ => None,
        })
        .collect()
}

#[cfg(unix)]
fn demo_calls() -> Value {
    let source = "import { demo } from 'bruh'; export default await demo.echo({})";
    json!([
        {"id":"direct-1","name":"demo.echo","args":"{}"},
        {"id":"script-1","name":"script","args":json!({"source":source}).to_string()},
    ])
}

#[cfg(unix)]
fn script_value(result: &(String, bool)) -> Value {
    assert!(!result.1, "{}", result.0);
    serde_json::from_str::<Value>(&result.0).unwrap_or_else(|_| Value::String(result.0.clone()))
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_tools_are_reached_through_script_and_refused_directly() {
    let results = run_with_demo_mcp(json!({}), demo_calls()).await;
    assert_eq!(
        results["direct-1"],
        (
            "`demo.echo` is not a direct tool; call it from inside `script`".to_owned(),
            true
        )
    );
    assert_eq!(script_value(&results["script-1"]), json!("hello from MCP"));
}

#[cfg(unix)]
#[tokio::test]
async fn with_the_flag_off_mcp_tools_are_direct_and_still_callable_from_script() {
    let results = run_with_demo_mcp(json!({"tools_mcp_only": false}), demo_calls()).await;
    assert_eq!(results["direct-1"], ("hello from MCP".to_owned(), false));
    assert_eq!(script_value(&results["script-1"]), json!("hello from MCP"));
}

#[tokio::test]
async fn local_modules_use_bruh_apis_and_keep_filesystem_reads_in_the_durable_audit() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("payload.txt"), "imported module payload").unwrap();
    std::fs::write(
        home.path().join("helper.ts"),
        r#"
        import { tools } from 'bruh';
        const payload = await tools.read({ path: 'payload.txt' });
        const length: number = payload.text.length;
        export default { payload: payload.text, length, url: import.meta.url };
        "#,
    )
    .unwrap();
    let (_, loaded) = run(
        home.path(),
        "import report from './helper.ts'; return JSON.stringify(report);",
        &[],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(!is_error, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["payload"], json!("imported module payload"));
    assert_eq!(value["length"], json!("imported module payload".len()));
    assert!(
        value["url"].as_str().unwrap().ends_with("/helper.ts"),
        "{value}"
    );
    let trace = loaded
        .records
        .iter()
        .find_map(|record| match record {
            bruh_core::session::SessionRecord::Execution(trace) => Some(trace),
            _ => None,
        })
        .expect("execution audit for imported code");
    for name in ["fs.realpath", "fs.open", "fs.read"] {
        assert!(
            trace
                .calls
                .iter()
                .any(|call| call.name == name && !call.is_error),
            "{name}: {:?}",
            trace.calls
        );
    }
    assert!(
        trace
            .calls
            .iter()
            .any(|call| call.name == "fs.open" && call.arguments.contains("helper.ts")),
        "{:?}",
        trace.calls
    );
    assert!(
        trace.calls.iter().any(|call| call.name == "read"
            && call.arguments.contains("payload.txt")
            && !call.is_error),
        "{:?}",
        trace.calls
    );
}

#[tokio::test]
async fn only_script_cannot_import_existing_local_files_without_read_authority() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("private.ts"),
        "console.log('unauthorized module evaluated sentinel'); export default 99;",
    )
    .unwrap();
    let (_, loaded) = run(
        home.path(),
        r#"
        try { await import('./private.ts'); return 'unexpected import'; }
        catch (error) { return JSON.stringify({ code: error.code, permission: error.permission, resource: error.resource }); }
        "#,
        &["--only", "script"],
    )
    .await;
    let (text, is_error) = result(&loaded);
    assert!(!is_error, "the guest catches the refusal: {text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        value,
        json!({
            "code":"ERR_ACCESS_DENIED",
            "permission":"FileSystemRead",
            "resource":home.path().join("private.ts"),
        })
    );
    assert!(
        !text.contains("unauthorized module evaluated sentinel"),
        "{text}"
    );
    assert!(loaded.records.iter().any(|record| matches!(record,
        bruh_core::session::SessionRecord::Execution(trace)
            if trace.calls.iter().any(|call| call.name.starts_with("fs.") && call.is_error && call.arguments.contains("private.ts"))
    )), "the refused module read must remain in the durable audit");
}
