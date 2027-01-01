use crate::{Host, Limits, Operation, TypeScriptTool, execute};
use bruh_core::{
    Agent, Item,
    execution::McpTool,
    managed::Managed,
    mock::{Mock, Script},
    tool::{ExposurePolicy, ToolCtx, ToolPresentation},
    tools,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

struct McpCatalog {
    ops: Vec<Operation>,
    calls: Mutex<Vec<(String, Value)>>,
}

#[async_trait::async_trait]
impl Host for McpCatalog {
    fn operations(&self) -> Vec<Operation> {
        self.ops.clone()
    }
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        self.calls
            .lock()
            .unwrap()
            .push((name.to_owned(), args.clone()));
        if name == "my-mcp.app-receipt" {
            return Ok(
                json!({"future_id":"task:mock","status":"approved","result":42,"tail":"app log"}),
            );
        }
        Ok(json!({ "called": name, "args": args }))
    }
}

#[tokio::test]
async fn task_sdk_uses_runtime_actions_and_respects_start_action_collisions() {
    let mcp_op = |tool: &str, startable: bool| Operation {
        name: format!("my-mcp.{tool}"),
        mcp: Some(McpTool {
            server: "my-mcp".into(),
            tool: tool.into(),
        }),
        input_schema: json!({"type":"object","x-bruh-background":startable,
            "properties":{"background":{"type":"boolean"}}}),
        ..Operation::default()
    };
    let host = Arc::new(McpCatalog {
        ops: vec![
            Operation {
                name: "tasks".into(),
                input_schema: json!({"type":"object","properties":{"action":{"enum":["tail","collect"]}}}),
                ..Operation::default()
            },
            Operation {
                name: "bash".into(),
                input_schema: json!({"type":"object","x-bruh-background":true,"properties":{
                    "command":{"type":"string"}, "background":{"type":"boolean"},
                    "service":{"type":"boolean"}, "timeout_ms":{"type":"integer"}, "computer":{"type":"string"}
                }}),
                ..Operation::default()
            },
            Operation {
                name: "worker".into(),
                input_schema: json!({"type":"object","x-bruh-background":true,"properties":{
                    "action":{"enum":["start"]}, "background":{"type":"boolean"}
                }}),
                ..Operation::default()
            },
            mcp_op("request-job", true),
            mcp_op("start", false),
            mcp_op("app-receipt", false),
        ],
        calls: Mutex::default(),
    });
    let exec = execute(
        r#"
        import { bash, tasks, mcp, tools, describe } from 'bruh';
        const finite = await bash.start({command: 'finite', timeoutMs: 9}, {timeoutMs: 42, background: false, computer: 'sample'});
        const service = await bash.service({command: 'service', timeout_ms: 9}, {timeoutMs: 21});
        const legacy = await bash.bg({command: 'legacy'}, {timeoutMs: 23});
        const start = mcp.my_mcp.tools.request_job.start;
        const remote = await start({});
        const standalone = await mcp.my_mcp.start({background: false});
        const action = await tools.worker.start({});
        const unsupported = await tasks.start(mcp.my_mcp.start, {}).catch(e => e.message);
        const revived = tasks.get({future_id: 'task:mock'});
        const appReceipt = await mcp.my_mcp.app_receipt({});
        if (appReceipt.status !== 'approved' || tasks.get(appReceipt).status !== 'approved') {
            throw new Error('an application status was replaced');
        }
        return { finite, service, legacy, remote, standalone, action, unsupported,
            appReceipt, wrappedReceipt: tasks.get(appReceipt),
            supports: 'start' in mcp.my_mcp.start,
            tail: await revived.tail(3),
            tailAlias: await tasks.tail({id: revived.id, lines: 4}),
            result: await revived.result(),
            discovered: describe(start).includes('Promise<TaskReceipt>') &&
                describe('bash.service').includes('TaskReceipt') &&
                describe('tasks.tail').includes('function tail(') &&
                describe('tasks.get').includes('.result()'),
        };
        "#,
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();
    let calls = host.calls.lock().unwrap();
    assert_eq!(
        *calls,
        vec![
            (
                "bash".into(),
                json!({"command":"finite","background":true,"timeout_ms":42,"computer":"sample"})
            ),
            (
                "bash".into(),
                json!({"command":"service","background":true,"service":true,"timeout_ms":21})
            ),
            (
                "bash".into(),
                json!({"command":"legacy","background":true,"timeout_ms":23})
            ),
            ("my-mcp.request-job".into(), json!({"background":true})),
            ("my-mcp.start".into(), json!({"background":false})),
            ("worker".into(), json!({"action":"start"})),
            ("my-mcp.app-receipt".into(), json!({})),
            (
                "tasks".into(),
                json!({"action":"tail","id":"task:mock","lines":3})
            ),
            (
                "tasks".into(),
                json!({"action":"tail","id":"task:mock","lines":4})
            ),
            ("tasks".into(), json!({"action":"collect","id":"task:mock"})),
        ]
    );
    assert_eq!(exec.value["supports"], false);
    assert_eq!(
        exec.value["appReceipt"],
        json!({"future_id":"task:mock","status":"approved","result":42,"tail":"app log"})
    );
    assert_eq!(
        exec.value["wrappedReceipt"],
        json!({"future_id":"task:mock","id":"task:mock","status":"approved","result":42,"tail":"app log"})
    );
    assert!(
        exec.value["unsupported"]
            .as_str()
            .unwrap()
            .contains("not advertised")
    );
    assert_eq!(exec.value["discovered"], true);
}

#[tokio::test]
async fn mcp_hierarchy_nests_hyphenated_servers_and_search_returns_callable_handles() {
    let host = Arc::new(McpCatalog {
        ops: vec![
            Operation {
                name: "my-mcp.my-tool".into(),
                description: "Fetch metrics from my-mcp cluster.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "cluster": { "type": "string" } },
                    "required": ["cluster"],
                    "additionalProperties": false
                }),
                output_schema: Some(json!({
                    "type": "object",
                    "properties": { "called": { "type": "string" }, "args": { "type": "object" } },
                    "required": ["called", "args"]
                })),
                mcp: Some(McpTool {
                    server: "my-mcp".into(),
                    tool: "my-tool".into(),
                }),
            },
            Operation {
                name: "warehouse.list_orders".into(),
                description: "List warehouse orders by cursor.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "cursor": { "type": "string" } },
                    "additionalProperties": false
                }),
                output_schema: None,
                mcp: Some(McpTool {
                    server: "warehouse".into(),
                    tool: "list_orders".into(),
                }),
            },
        ],
        calls: Mutex::default(),
    });

    let pointer = crate::discovery::nested_pointer(&host.ops);
    assert!(pointer.contains("mcp.<server>.<function>"), "{pointer}");
    assert!(pointer.contains("my_mcp(1), warehouse(1)"), "{pointer}");

    let exec = execute(
        r#"
        import { mcp, tools } from 'bruh';
        const directBracket = await mcp['my-mcp'].tools['my-tool']({ cluster: 'eu-1' });
        const directAlias = await mcp.my_mcp.tools.my_tool({ cluster: 'eu-2' });
        const directIdent = await mcp.warehouse.tools.list_orders({ cursor: '0' });

        // Search returns live callable handles, not dead strings!
        const [hit] = mcp.search('metrics cluster');
        const fromHit = await hit({ cluster: 'from-handle' });
        const [serverHit] = mcp['my-mcp'].search('my-tool');
        const fromServerHit = await serverHit.invoke({ cluster: 'from-server-search' });
        const [globalHit] = tools.search('warehouse cursor');
        const fromGlobalHit = await globalHit({ cursor: '2' });

        const byPath = await tools.call('mcp.my-mcp.tools.my-tool', { cluster: 'by-path' });
        const descByHandle = tools.describe(hit);
        const descByPath = tools.describe('mcp.my-mcp.tools.my-tool');

        return {
            servers: mcp.list(),
            directBracket,
            directAlias,
            directIdent,
            fromHit,
            fromServerHit,
            fromGlobalHit,
            byPath,
            hitMeta: {
                name: hit.name,
                path: hit.path,
                server: hit.server,
                toolName: hit.toolName,
                signature: hit.signature,
            },
            descMatches: descByHandle.declaration === descByPath.declaration,
            serializedSearch: mcp['my-mcp'].search('my-tool'),
        };
        "#,
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();

    assert_eq!(exec.value["servers"], json!(["my-mcp", "warehouse"]));
    assert_eq!(
        exec.value["directBracket"],
        json!({ "called": "my-mcp.my-tool", "args": { "cluster": "eu-1" } })
    );
    assert_eq!(
        exec.value["directAlias"],
        json!({ "called": "my-mcp.my-tool", "args": { "cluster": "eu-2" } })
    );
    assert_eq!(
        exec.value["directIdent"],
        json!({ "called": "warehouse.list_orders", "args": { "cursor": "0" } })
    );
    assert_eq!(
        exec.value["fromHit"],
        json!({ "called": "my-mcp.my-tool", "args": { "cluster": "from-handle" } })
    );
    assert_eq!(
        exec.value["fromServerHit"],
        json!({ "called": "my-mcp.my-tool", "args": { "cluster": "from-server-search" } })
    );
    assert_eq!(
        exec.value["fromGlobalHit"],
        json!({ "called": "warehouse.list_orders", "args": { "cursor": "2" } })
    );
    assert_eq!(
        exec.value["byPath"],
        json!({ "called": "my-mcp.my-tool", "args": { "cluster": "by-path" } })
    );
    assert_eq!(exec.value["hitMeta"]["path"], "mcp.my-mcp.tools.my-tool");
    assert_eq!(exec.value["hitMeta"]["server"], "my-mcp");
    assert_eq!(exec.value["hitMeta"]["toolName"], "my-tool");
    assert!(
        exec.value["hitMeta"]["signature"]
            .as_str()
            .unwrap()
            .starts_with("mcp[\"my-mcp\"].tools[\"my-tool\"]("),
        "{}",
        exec.value["hitMeta"]["signature"]
    );
    assert_eq!(exec.value["descMatches"], true);
    assert_eq!(exec.value["serializedSearch"][0]["name"], "my-mcp.my-tool");
}

#[tokio::test]
async fn script_only_mode_exposes_one_tool_and_runs_builtins_tasks_and_diffs_natively() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    std::fs::write(
        cwd.join("calc.py"),
        "def calc(x):\n    return x + 1\n\ndef label():\n    return 'draft'\n",
    )
    .unwrap();

    let registry = tools::builtin();
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    registry.set_exposure_policy(Managed::fixed(ExposurePolicy::DirectOnly(
        ["script"].into_iter().map(String::from).collect(),
    )));

    let script_source = r#"
        import { read, edit, write, bash, tasks } from 'bruh';
        const before = await read.text('calc.py');
        // Single replacement + tuple batch replacement
        await edit('calc.py', 'return x + 1', 'return x * 10');
        await edit('calc.py', [['draft', 'ready']]);

        // Shell-safe tagged template interpolation (must not execute $(...))
        const unsafeArg = "$(echo PWNED) 'quoted'";
        const echoed = `${await bash`printf '%s' ${unsafeArg}`}`;
        const okCheck = await bash('printf ready');
        const [failing, independent] = await Promise.all([
            bash('printf partial; exit 7'),
            bash('printf independent'),
        ]);
        const rejected = async f => {
            try {
                await f();
                return null;
            } catch (err) {
                return err.message;
            }
        };
        const real124 = await bash('exit 124');
        const timeout = await rejected(() => bash('sleep 2', {timeoutMs: 40}));
        const spilled = await bash('printf "%070000d" 0; exit 42');

        // Background task management via TaskHandle
        const bg = await bash.bg('sleep 0.8 && printf bg-done');
        const listed = await tasks.list();
        const peek = await bg.status();
        const bgOut = await bg.wait();
        const finite = await bash.start('printf partial; exit 7');
        const receipt = JSON.parse(JSON.stringify(finite));
        const recovered = tasks.get(receipt);
        if (typeof receipt.status !== 'string' || (await recovered.status()).id !== finite.id) {
            throw new Error('task receipt did not round-trip its status');
        }
        const firstResult = await recovered.result();
        const repeatedResult = await finite.result();
        if (firstResult.exitCode !== 7 || firstResult.stdout !== 'partial' ||
            JSON.stringify(firstResult) !== JSON.stringify(repeatedResult)) {
            throw new Error('task result did not preserve the nonzero shell exit');
        }

        const longJob = await tasks.start(bash, { command: 'sleep 30' });
        const pending = await Promise.all([
            longJob.collect({waitMs: 20}),
            longJob.wait({waitMs: 20}),
            tasks.wait(longJob.id, {waitMs: 20}),
            tasks.collect(longJob, {waitMs: 20}),
            tasks.collect({id: longJob.id, waitMs: 20}),
            tasks.collect(longJob, {waitMs: 0}),
        ]);
        const boundedWaits = pending.every(r => r.id === longJob.id && !r.ready && !r.future_id);
        const cancelled = await longJob.cancel();

        await write.json('summary.json', {
            hadBefore: before.includes('x + 1'),
            echoed,
            okStdout: okCheck.stdout,
            failCode: failing.exitCode,
            failStdout: failing.stdout,
            independent: independent.stdout,
            normal124: real124.exitCode === 124,
            timeout: timeout?.includes('timed out'),
            spillCode: spilled.exitCode,
            spillWhole: spilled.stdout === '0'.repeat(70000),
            listedCount: listed.length,
            peekTool: peek.tool,
            bgOut: String(bgOut.stdout ?? bgOut).trim(),
            boundedWaits,
            cancelled: cancelled.cancelled,
        });
        return await read.json('summary.json');
    "#;

    let script_spec: Script = serde_json::from_value(json!({
        "steps": [
            {
                "expected_tools": ["script"],
                "calls": [{
                    "id": "call-1",
                    "name": "script",
                    "args": json!({ "source": script_source }).to_string()
                }]
            },
            {
                "expected_tools": ["script"],
                "text": "all script-native operations verified"
            }
        ]
    }))
    .unwrap();
    let provider = Arc::new(Mock::new(script_spec));

    let mut agent = Agent::new(provider, registry.clone(), ToolCtx { cwd: cwd.clone() });
    // Even after Agent installs `tasks`, ONLY `script` is advertised!
    let advertised = registry.specs();
    let [script] = advertised.as_slice() else {
        panic!("expected only script, got {advertised:?}");
    };
    assert_eq!(script.name, "script");

    let (tx, mut rx) = bruh_core::event::channel();
    agent.run("Run script-only workflow.", &tx).await.unwrap();
    drop(tx);

    let updated = std::fs::read_to_string(cwd.join("calc.py")).unwrap();
    assert_eq!(
        updated,
        "def calc(x):\n    return x * 10\n\ndef label():\n    return 'ready'\n"
    );
    let summary: Value =
        serde_json::from_str(&std::fs::read_to_string(cwd.join("summary.json")).unwrap()).unwrap();
    assert_eq!(
        summary,
        json!({
            "hadBefore": true,
            "echoed": "$(echo PWNED) 'quoted'",
            "okStdout": "ready",
            "failCode": 7,
            "failStdout": "partial",
            "independent": "independent",
            "normal124": true,
            "timeout": true,
            "spillCode": 42,
            "spillWhole": true,
            "listedCount": 1,
            "peekTool": "bash",
            "bgOut": "bg-done",
            "boundedWaits": true,
            "cancelled": true,
        })
    );

    // Nested `edit` and `write` calls populate per-file diffs on CodeExecution!
    let mut diff_paths = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let bruh_core::Event::ToolEnd {
            presentation: Some(ToolPresentation::CodeExecution(exec)),
            ..
        } = event
        {
            assert!(exec.calls.iter().any(|call| {
                call.name == "bash" && call.is_error && call.result == "partial\n(exit 7)"
            }));
            assert!(exec.calls.iter().any(|call| {
                call.name == "bash"
                    && !call.is_error
                    && call.arguments.contains("printf independent")
            }));
            for file in exec.files {
                if let Some(path) = file.path {
                    diff_paths.push(path);
                }
            }
        }
    }
    diff_paths.sort();
    assert_eq!(diff_paths, vec!["calc.py", "summary.json"]);

    let items = agent.items();
    let result_text = items
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                output, is_error, ..
            } => {
                assert!(!is_error, "{output}");
                Some(output.as_str())
            }
            _ => None,
        })
        .unwrap();
    assert!(
        result_text.contains("bgOut: bg-done"),
        "{result_text}"
    );
    agent.tasks().shutdown(bruh_core::process::GRACE).await;
}

#[tokio::test]
async fn task_handle_reconstructs_real_bash_work_across_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let registry = tools::builtin();
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    let launch = r#"
        const job = await bash.start(
            "echo $$ > leader; printf 'waiting\\n'; while [ ! -f release ]; do sleep 0.02; done; printf done; exit 7",
            {timeoutMs: 10000},
        );
        await write('job-id', job.id);
        return 'launched';
    "#;
    let inspect = r#"
        const job = tasks.get(await read.text('job-id'));
        const status = await job.status();
        if (status.tool !== 'bash' || status.ready) throw new Error('expected pending Bash job');
        let output = '';
        for (let i = 0; i < 100 && !output.includes('waiting'); i++) {
            output = await job.tail(3).catch(() => '');
            if (!output.includes('waiting')) await sleep(20);
        }
        if (!output.includes('waiting')) throw new Error('no live Bash output');
        const pid = Number(await read.text('leader'));
        const live = await job.status();
        const listed = (await tasks.list()).find(t => t.id === job.id);
        if (!(pid > 1) || live.pid !== pid || live.pgid !== pid || listed?.pid !== pid || listed.pgid !== pid) {
            throw new Error('wrong live shell IDs: ' + JSON.stringify({pid, live, listed}));
        }
        await write('release', 'go');
        const result = await job.result();
        const done = await job.status();
        if (result.pid !== pid || result.pgid !== pid || 'pid' in done || 'pgid' in done) {
            throw new Error('wrong historical IDs: ' + JSON.stringify({pid, result, done}));
        }
        if (result.exitCode !== 7 || result.stdout !== 'waiting\ndone') {
            throw new Error('wrong Bash result: ' + JSON.stringify(result));
        }
        return 'recovered';
    "#;
    let spec: Script = serde_json::from_value(json!({"steps":[
        {"calls":[{"id":"launch", "name":"script", "args":json!({"source":launch}).to_string()}]},
        {"calls":[{"id":"inspect", "name":"script", "args":json!({"source":inspect}).to_string()}]},
        {"text":"done"}
    ]}))
    .unwrap();
    let mut agent = Agent::new(Arc::new(Mock::new(spec)), registry, ToolCtx { cwd });
    let (tx, _rx) = bruh_core::event::channel();
    agent
        .run("Observe unfinished work in a second script.", &tx)
        .await
        .unwrap();
    agent.tasks().shutdown(bruh_core::process::GRACE).await;
    let items = agent.items();
    let results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult {
                output, is_error, ..
            } => {
                assert!(!is_error, "{output}");
                Some(output.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(results, ["launched", "recovered"]);
}

#[tokio::test]
async fn a_script_polling_ready_ends_when_another_script_collects_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let registry = tools::builtin();
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    let launch = r#"
        const job = await bash.start('while [ ! -f release ]; do sleep 0.02; done; printf hi');
        await write('job-id', job.id);
        return 'launched';
    "#;
    // The result is collected between this script's first and second look.
    let poll = r#"
        const job = tasks.get(await read.text('job-id'));
        let status = await job.status();
        if (status.ready) throw new Error('expected pending Bash job');
        await write('polled', 'yes');
        while (!fs.existsSync('taken')) await sleep(20);
        while (!status.ready) {
            status = await job.status();
            await sleep(20);
        }
        return [status.state, status.ready, status.collected, (await job.result()).stdout].join();
    "#;
    let collect = r#"
        while (!fs.existsSync('polled')) await sleep(20);
        await write('release', 'go');
        await tasks.get(await read.text('job-id')).result();
        await write('taken', 'yes');
        const poller = (await tasks.list()).find(t => t.tool === 'script');
        return await poller.collect({waitMs: 5000});
    "#;
    let args = |source, background| {
        json!({"source":source,"background":background,"timeout_ms":15000}).to_string()
    };
    let spec: Script = serde_json::from_value(json!({"steps":[
        {"calls":[{"id":"launch", "name":"script", "args":args(launch, false)}]},
        {"calls":[{"id":"poll", "name":"script", "args":args(poll, true)}]},
        {"calls":[{"id":"collect", "name":"script", "args":args(collect, false)}]},
        {"text":"done"}
    ]}))
    .unwrap();
    let mut agent = Agent::new(Arc::new(Mock::new(spec)), registry, ToolCtx { cwd });
    let (tx, _rx) = bruh_core::event::channel();
    agent
        .run("Poll a task that another script collects.", &tx)
        .await
        .unwrap();
    agent.tasks().shutdown(bruh_core::process::GRACE).await;
    let collected = agent.items().iter().find_map(|item| match item {
        Item::ToolResult { id, output, .. } if id == "collect" => Some(output.as_str()),
        _ => None,
    });
    assert_eq!(collected, Some("finished,true,true,hi"));
}

#[tokio::test]
async fn background_script_reports_only_its_single_live_awaited_shell() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let registry = tools::builtin();
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    let launch = r#"
        const run = name => bash(`echo ${name}:$$; while [ ! -f ${name} ]; do sleep 0.02; done`);
        const first = run('first');
        while (!fs.existsSync('overlap')) await sleep(20);
        const second = run('second');
        await first;
        await write('finished-first', 'yes');
        await second;
        return 'both finished';
    "#;
    let inspect = r#"
        const script = (await tasks.list()).find(t => t.tool === 'script');
        const leader = async name => {
            for (;;) {
                const line = (await script.tail()).split('\n').find(s => s.startsWith(name + ':'));
                if (line) return Number(line.split(':')[1]);
                await sleep(20);
            }
        };
        const check = async pid => {
            const listed = (await tasks.list()).find(t => t.id === script.id);
            for (const t of [listed, await script.status()]) {
                if (t.state !== 'running' || t.pid !== pid || t.pgid !== pid) {
                    throw new Error('wrong script IDs: ' + JSON.stringify({pid,t}));
                }
            }
        };
        await check(await leader('first'));
        await write('overlap', 'go');
        const second = await leader('second');
        await check(undefined);
        await write('first', 'go');
        while (!fs.existsSync('finished-first')) await sleep(20);
        await check(second);
        await write('second', 'go');
        return await script.result();
    "#;
    let args = |source, background| {
        json!({"source":source,"background":background,"timeout_ms":15000}).to_string()
    };
    let spec: Script = serde_json::from_value(json!({"steps":[
        {"calls":[{"id":"launch", "name":"script", "args":args(launch, true)}]},
        {"calls":[{"id":"inspect", "name":"script", "args":args(inspect, false)}]},
        {"text":"done"}
    ]}))
    .unwrap();
    let mut agent = Agent::new(Arc::new(Mock::new(spec)), registry, ToolCtx { cwd });
    let (tx, _rx) = bruh_core::event::channel();
    agent.run("Observe overlapping shells.", &tx).await.unwrap();
    agent.tasks().shutdown(bruh_core::process::GRACE).await;
    let output = agent.items().iter().find_map(|item| match item {
        Item::ToolResult { id, output, .. } if id == "inspect" => Some(output.as_str()),
        _ => None,
    });
    assert_eq!(output, Some("both finished"));
}

/// Runs one script through an agent in script-only mode with the real
/// builtins in a fresh directory: the model-facing result and whether it failed.
async fn script_result(source: &str) -> (String, bool) {
    script_with_registry(source, tools::builtin()).await
}

#[tokio::test]
async fn typed_start_validates_the_result_not_the_receipt() {
    use bruh_core::tool::{Async, Done, Tool, ToolDef, ToolOut};

    struct Typed(&'static str);
    #[async_trait::async_trait]
    impl Tool for Typed {
        fn output_schema(&self) -> Option<Value> {
            Some(json!({"type": self.0}))
        }

        async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
            assert_eq!(args["background"], true);
            let text = self.0 == "string";
            ToolOut::deferred(async move {
                if text || args["invalid"] == true {
                    Done::ok("[42]")
                } else {
                    Done::json(json!(42))
                }
            })
        }
    }

    let registry = tools::builtin();
    for (name, kind) in [("counted", "number"), ("literal", "string")] {
        registry
            .register(
                Arc::new(Typed(kind)),
                ToolDef {
                    name: name.into(),
                    description: "Typed worker".into(),
                    parameters: json!({"type":"object","properties":{"invalid":{"type":"boolean"}}}),
                    asyncness: Async::Sometimes,
                    concurrency: Default::default(),
                },
            )
            .unwrap();
    }
    let (output, failed) = script_with_registry(
        r#"
        const worker = tools.get('counted');
        const job = await worker.start({});
        for (const signature of [worker.signature, worker.describe().declaration,
                describe('counted'), search('counted')]) {
            if (!signature.includes('number | TaskReceipt<number>')) {
                throw new Error('missing background variant in discovery: ' + signature);
            }
        }
        const raw = await tools.call('counted', {background: true});
        if (await raw.result() !== 42) throw new Error('bad raw launch');
        const text = await tools.get('literal').start({});
        const invalid = await worker.start({invalid: true});
        const error = await invalid.result().then(() => '', e => e.message);
        return JSON.stringify([await job.result(), await tasks.get(job.id).result(),
            await text.result(), await text.result(), error.includes('invalid tool output')]);
        "#,
        registry,
    )
    .await;
    assert!(!failed, "{output}");
    assert_eq!(output, r#"[42,42,"[42]","[42]",true]"#);
}

async fn script_with_registry(source: &str, registry: bruh_core::tool::Registry) -> (String, bool) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    registry.set_exposure_policy(Managed::fixed(ExposurePolicy::DirectOnly(
        ["script"].into_iter().map(String::from).collect(),
    )));
    let steps: Script = serde_json::from_value(json!({
        "steps": [
            {"calls": [{"id": "call-1", "name": "script", "args": json!({ "source": source }).to_string()}]},
            {"text": "done"}
        ]
    }))
    .unwrap();
    let mut agent = Agent::new(
        Arc::new(Mock::new(steps)),
        registry,
        ToolCtx { cwd: cwd.clone() },
    );
    let (tx, _rx) = bruh_core::event::channel();
    agent.run("run it", &tx).await.unwrap();
    let result = agent
        .items()
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                output, is_error, ..
            } => Some((output.to_string(), *is_error)),
            _ => None,
        })
        .expect("a script result");
    agent.tasks().shutdown(bruh_core::process::GRACE).await;
    result
}

/// What \`bash\` resolves to (docs/specs/scripting.md#native-bindings): the
/// exit status and both streams for every command that exited, a nonzero exit
/// as data, never parsed, and rejections only where there is no exit status.
#[tokio::test]
async fn bash_resolves_the_exit_status_and_both_streams() {
    let (output, is_error) = script_result(r#"
        const [ok, failed, noMatch, both] = await Promise.all([
            bash('printf fine'),
            bash('echo partial; exit 3'),
            bash('printf "a\nb\n" | grep zzz'),
            bash('echo to-out; echo to-err >&2'),
        ]);
        const json = JSON.parse((await bash(`printf '{"n":[1,2]}'`)).stdout);
        const unparsed = await bash(`printf '[1]'`);
        const dir = await bash('pwd');
        const shell = await bash('echo $$');
        if (shell.pid !== Number(shell.stdout) || shell.pgid !== shell.pid || !(failed.pid > 1)) {
            throw new Error('missing shell IDs');
        }
        const chained = await bash`printf '%s' ${dir.stdout.trim()} | wc -c`;
        const rejected = async f => { try { await f(); return null; } catch (e) { return e.message; } };
        const bigOut = await bash('head -c 100000 /dev/zero | tr "\\0" o; echo tail >&2; exit 5');
        const bigErr = await bash('echo small; head -c 90000 /dev/zero | tr "\\0" e >&2');
        return JSON.stringify({
            ok: [ok.exitCode, ok.stdout, ok.stderr],
            failed: [failed.exitCode, failed.stdout, failed.stderr],
            noMatch: [noMatch.exitCode, noMatch.stdout, noMatch.stderr],
            both: [both.stdout, both.stderr],
            keys: Object.keys(both),
            template: `<${ok}>`,
            concatenated: 'x' + ok,
            string: String(ok),
            json: json.n,
            unparsed: typeof unparsed.stdout,
            chained: Number(chained.stdout.trim()) === dir.stdout.trim().length,
            bigOut: [bigOut.exitCode, bigOut.stdout === 'o'.repeat(100000), bigOut.stderr],
            bigErr: [bigErr.exitCode, bigErr.stdout, bigErr.stderr === 'e'.repeat(90000)],
            timeout: await rejected(() => bash('echo started; sleep 5', {timeoutMs: 100})),
            signal: await rejected(() => bash('kill -9 $$')),
        });
    "#)
    .await;
    assert!(!is_error, "{output}");
    let value: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(value["ok"], json!([0, "fine", ""]));
    assert_eq!(value["failed"], json!([3, "partial\n", ""]));
    assert_eq!(value["noMatch"], json!([1, "", ""]));
    assert_eq!(value["both"], json!(["to-out\n", "to-err\n"]));
    assert_eq!(value["keys"], json!(["exitCode", "stdout", "stderr"]));
    assert_eq!(value["template"], "<fine>");
    assert_eq!(value["concatenated"], "xfine");
    assert_eq!(value["string"], "fine");
    assert_eq!(value["json"], json!([1, 2]));
    assert_eq!(value["unparsed"], "string");
    assert_eq!(value["chained"], true);
    assert_eq!(value["bigOut"], json!([5, true, "tail\n"]));
    assert_eq!(value["bigErr"], json!([0, "small\n", true]));
    assert!(
        value["timeout"].as_str().unwrap().contains("timed out after 100ms"),
        "{value}"
    );
    assert!(
        value["signal"]
            .as_str()
            .unwrap()
            .contains("killed by SIGKILL"),
        "{value}"
    );
}

/// The model reads a returned or logged result once, each field once.
#[tokio::test]
async fn a_returned_bash_result_reads_as_its_three_fields() {
    let (output, is_error) =
        script_result("return await bash('echo out; echo err >&2; exit 2');").await;
    assert!(!is_error, "{output}");
    assert_eq!(
        output,
        "exitCode: 2\nstdout: <<<\nout\n>>>\nstderr: <<<\nerr\n>>>"
    );
    let (output, _) = script_result("console.log(await bash('printf a; printf b >&2'));").await;
    assert_eq!(output.matches('a').count(), 1, "{output}");
    assert!(output.contains("exitCode"), "{output}");
}

/// Removed without compatibility: \`bash.nothrow\`, \`bash.text\` and \`bash.json\`
/// are not there, and saying so points at what \`bash\` resolves.
#[tokio::test]
async fn the_old_bash_helpers_are_gone() {
    for helper in ["nothrow", "text", "json"] {
        let (output, is_error) = script_result(&format!("return await bash.{helper}('true');")).await;
        assert!(is_error, "{helper}: {output}");
        assert!(
            output.contains("{exitCode, stdout, stderr}"),
            "{helper}: {output}"
        );
    }
}

#[tokio::test]
async fn omitted_tools_are_not_installed_as_script_globals_or_exports() {
    struct ReadOnlyHost;
    #[async_trait::async_trait]
    impl Host for ReadOnlyHost {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "read".into(),
                description: "Read".into(),
                input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
                output_schema: None,
                mcp: None,
            }]
        }
        async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            assert_eq!(name, "read");
            Ok(
                json!({ "text": format!("contents of {}", args["path"].as_str().unwrap()), "read": { "truncated": false } }),
            )
        }
    }

    let exec = execute(
        r#"
        export default {
            hasRead: typeof read,
            hasEdit: typeof edit,
            hasWrite: typeof write,
            hasBash: typeof bash,
            hasTasks: typeof tasks,
            text: await read.text('hello.txt'),
        };
        "#,
        Arc::new(ReadOnlyHost),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        exec.value,
        json!({
            "hasRead": "function",
            "hasEdit": "undefined",
            "hasWrite": "undefined",
            "hasBash": "undefined",
            "hasTasks": "undefined",
            "text": "contents of hello.txt",
        })
    );
}

/// A top-level operation that is not a script-native built-in, such as
/// `generate_image`, is a top-level function: `describe` shows it as one, so
/// it is a global and a `bruh` export, not only `tools.generate_image`.
#[tokio::test]
async fn top_level_operations_are_globals_and_exports() {
    struct ImageHost;
    #[async_trait::async_trait]
    impl Host for ImageHost {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "generate_image".into(),
                description: "Generate an image".into(),
                input_schema: json!({"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}),
                output_schema: None,
                mcp: None,
            }]
        }
        async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            assert_eq!(name, "generate_image");
            Ok(json!({ "prompt": args["prompt"] }))
        }
    }

    let exec = execute(
        r#"
        import { generate_image as imported } from 'bruh';
        export default {
            global: typeof generate_image,
            same: imported === generate_image && tools.generate_image === generate_image,
            result: await generate_image({ prompt: 'a cat' }),
            described: describe().includes('function generate_image('),
        };
        "#,
        Arc::new(ImageHost),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        exec.value,
        json!({
            "global": "function",
            "same": true,
            "result": { "prompt": "a cat" },
            "described": true,
        })
    );
}

#[tokio::test]
async fn skills_list_attaches_load_handles_and_load_accepts_string_id() {
    struct SkillsHost(Mutex<Vec<Value>>);
    #[async_trait::async_trait]
    impl Host for SkillsHost {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "skills".into(),
                description: "List or load skills".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "load"] },
                        "skill": { "type": "string" }
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }),
                output_schema: None,
                mcp: None,
            }]
        }
        async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            assert_eq!(name, "skills");
            self.0.lock().unwrap().push(args.clone());
            if args["action"] == "list" {
                Ok(
                    json!({ "skills": [{ "name": "eval-receipt", "description": "Create receipt" }] }),
                )
            } else {
                Ok(json!({ "loaded": args["skill"] }))
            }
        }
    }

    let host = Arc::new(SkillsHost(Mutex::default()));
    let exec = execute(
        r#"
        const listed = await skills.list();
        const found = listed.find((s: any) => s.name === 'eval-receipt');
        const viaHandle = await found.load();
        const viaString = await skills.load('eval-receipt');
        return { listed, viaHandle, viaString };
        "#,
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(exec.value["viaHandle"], json!({ "loaded": "eval-receipt" }));
    assert_eq!(exec.value["viaString"], json!({ "loaded": "eval-receipt" }));
    assert_eq!(
        exec.value["listed"],
        json!({ "skills": [{ "name": "eval-receipt", "description": "Create receipt" }] })
    );
}

#[tokio::test]
async fn a_failed_script_shows_its_logs_apart_from_its_error_and_the_model_reads_both() {
    let dir = tempfile::tempdir().unwrap();
    let registry = tools::builtin();
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    let spec: Script = serde_json::from_value(json!({"steps": [
        {"calls": [{"id": "s", "name": "script", "args": json!({
            "source": "console.log('before'); throw new Error('boom');"
        }).to_string()}]},
        {"text": "seen"}
    ]}))
    .unwrap();
    let mut agent = Agent::new(
        Arc::new(Mock::new(spec)),
        registry,
        ToolCtx {
            cwd: dir.path().to_path_buf(),
        },
    );
    let (tx, mut rx) = bruh_core::event::channel();
    agent.run("fail", &tx).await.unwrap();
    drop(tx);
    let mut shown = None;
    while let Ok(event) = rx.try_recv() {
        if let bruh_core::Event::ToolEnd {
            presentation: Some(ToolPresentation::CodeExecution(exec)),
            ..
        } = event
        {
            shown = Some(exec);
        }
    }
    let shown = shown.expect("a presentation");
    assert_eq!(shown.logs, vec!["before".to_string()]);
    let error = shown.error.expect("an error");
    assert!(
        error.contains("boom") && !error.contains("before"),
        "{error}"
    );
    let output = agent
        .items()
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                output,
                is_error: true,
                ..
            } => Some(output.clone()),
            _ => None,
        })
        .expect("a failed result");
    assert!(output.starts_with("before\nError: boom"), "{output}");
}

#[tokio::test]
async fn browser_eval_and_text_fit_through_the_script_host() {
    use bruh_core::tool::{Tool, ToolOut};

    struct BrowserHost(bruh_browser::Browser);

    #[async_trait::async_trait]
    impl Host for BrowserHost {
        fn operations(&self) -> Vec<Operation> {
            FakeBrowser {
                calls: Mutex::default(),
            }
            .operations()
        }

        async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            assert_eq!(name, "browser");
            match self.0.run(args, &ToolCtx { cwd: ".".into() }).await {
                ToolOut::Done(done) => done.code_value(false),
                _ => panic!("expected a browser result"),
            }
        }
    }

    let firefox = bruh_browser::testing::FakeFirefox::start().await;
    let small = "a".repeat(300_000);
    let huge = "\0".repeat(550_000);
    let page_text = bruh_browser::testing::page_text_script();
    firefox.answer("ordinary()", json!({ "type": "string", "value": small }));
    firefox.answer("oversized()", json!({ "type": "string", "value": huge }));
    for (expression, text) in [("structured()", &small), ("oversizedArray()", &huge)] {
        firefox.answer(
            expression,
            json!({ "type": "array", "value": [
            { "type": "string", "value": text }
        ] }),
        );
    }
    firefox.answer(&page_text, json!({ "type": "string", "value": small }));
    firefox.set_page(
        &firefox.tabs()[0],
        "https://example.test/",
        &"t".repeat(1_100_000),
    );
    firefox.answer_containing(
        "const __bruhReadiness = true;",
        json!({
            "type": "string",
            "value": json!({
                "url": "https://example.test/", "ready_state": "complete", "content": true,
                "busy": false, "redirect": false, "matched": false, "quiet_ms": 500, "age_ms": 500,
            }).to_string(),
        }),
    );
    let host = Arc::new(BrowserHost(firefox.browser()));

    let result = execute(
        r#"
        const ordinary = await browser.eval('ordinary()');
        let reason;
        try { await browser.eval('oversized()'); } catch (e) { reason = e.message; }
        const prefix = await browser.eval('oversized()', { allowTruncated: true });
        const raw = await browser({ action: 'eval', script: 'structured()', screenshot: true });
        const arrayCut = await browser.eval('oversizedArray()', { allowTruncated: true });
        const page = await browser.text();
        let waitError;
        try { await browser.waitFor({ selector: '#missing' }, { timeoutMs: 250 }); }
        catch (e) { waitError = e.message; }
        return {
            ordinary: ordinary.length, reason, prefix: prefix.length, page: page.length,
            structured: raw.value[0].length, truncated: raw.truncated, url: raw.url,
            title: raw.title, note: raw.note, arrayCut, waitError,
        };
        "#,
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();
    let v = result.value;
    assert_eq!(v["ordinary"], 300_000);
    assert!(v["reason"].as_str().unwrap().contains("the string is cut"));
    assert_eq!(v["prefix"], 87_381);
    assert_eq!(v["page"], 300_000);
    assert_eq!(v["structured"], 300_000);
    assert_eq!(v["truncated"], false);
    assert_eq!(v.get("url"), Some(&Value::Null));
    assert_eq!(v.get("title"), Some(&Value::Null));
    assert_eq!(v.get("arrayCut"), Some(&Value::Null));
    assert_eq!(v["note"], "oversized reply metadata omitted");
    assert!(v["waitError"].as_str().unwrap().contains("not ready"));
    assert!(firefox.count("browsingContext.captureScreenshot") > 0);

    firefox.answer(&page_text, json!({ "type": "string", "value": huge }));
    firefox.fail("browsingContext.captureScreenshot", true);
    let result = execute(
        r#"
        const raw = await browser({ action: 'text', screenshot: true });
        return { len: raw.text.length, truncated: raw.truncated, url: raw.url, title: raw.title };
        "#,
        host,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.value,
        json!({ "len": 87_381, "truncated": true, "url": null, "title": null })
    );
}

/// The browser's own SDK (docs/specs/scripting.md#the-browser): positional
/// subjects, camelCase options and values, eval returning the value itself.
struct FakeBrowser {
    calls: Mutex<Vec<Value>>,
}

#[async_trait::async_trait]
impl Host for FakeBrowser {
    fn operations(&self) -> Vec<Operation> {
        vec![Operation {
            name: "browser".into(),
            description: "Drive a real Firefox.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": [
                        "navigate", "back", "click", "move", "type", "eval", "text", "read_page",
                        "form_fill", "form_input", "tabs", "tab", "screenshot", "set_viewport",
                        "scroll", "key", "close", "new_tab"
                    ] },
                    "url": { "type": "string" },
                },
                "required": ["action"],
            }),
            output_schema: None,
            mcp: None,
        }]
    }
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        assert_eq!(name, "browser");
        self.calls.lock().unwrap().push(args.clone());
        let place = json!({ "url": "https://shop.example/", "title": "Shop" });
        let with = |mut value: Value| {
            for (k, v) in place.as_object().unwrap() {
                value[k] = v.clone();
            }
            value
        };
        Ok(match args["action"].as_str().unwrap() {
            "eval" => match args["script"].as_str().unwrap() {
                "undefined" if args["wait_for"]["text"] == "never" => with(json!({
                    "value": null, "type": "undefined", "truncated": false,
                    "readiness": { "state": "loading", "timed_out": true, "elapsed_ms": 300, "matched": false },
                })),
                "undefined" => with(json!({
                    "value": null, "type": "undefined", "truncated": false,
                    "readiness": { "state": "ready", "timed_out": false, "elapsed_ms": 12, "matched": true },
                })),
                "huge()" => with(json!({
                    "value": null, "type": "array", "truncated": true, "note": "the value is too big",
                })),
                script => with(
                    json!({ "value": { "script": script, "page_key": 1 }, "type": "object", "truncated": false }),
                ),
            },
            "text" => with(json!({ "text": "the page", "truncated": false })),
            "read_page" => with(json!({
                "elements": ["button \"Save\" [ref_ab_1]"], "truncated": true, "next_cursor": "c1",
            })),
            "tabs" => {
                json!({ "tabs": [{ "index": 0, "url": "https://shop.example/", "current": true }] })
            }
            "close" => json!({ "closed": true }),
            "new_tab" => {
                json!({ "result": "opened tab 3", "index": 3, "url": "about:blank", "title": null })
            }
            _ => with(json!({
                "result": format!("did {}", args["action"].as_str().unwrap()),
                "elements": ["button \"Save\" [ref_ab_1]"],
                "more_elements": 3,
                "opened_tabs": ["https://other.example/"],
            })),
        })
    }
}

#[tokio::test]
async fn browser_is_a_page_api_not_an_action_tool() {
    let host = Arc::new(FakeBrowser {
        calls: Mutex::default(),
    });
    let exec = execute(
        r#"
        const navigated = await browser.navigate('https://shop.example/', { waitFor: { text: 'Cart' }, freshProfile: true });
        const raw = await browser.navigate({ url: 'https://raw.example/' });
        await browser.click('ref_ab_1');
        await browser.click(5, 6, { button: 'right' });
        await browser.click({ x: 1, y: 2 });
        await browser.hover('ref_ab_1');
        await browser.type('ref_ab_2', 'hi');
        await browser.type('hello', { ref: 'ref_ab_3' });
        await browser.press('Enter');
        await browser.scroll(500);
        await browser.scroll({ deltaY: -100, x: 3, y: 4 });
        await browser.formFill({ ref_ab_1: 'a', ref_ab_2: true });
        await browser.formFill([['ref_ab_1', 'b'], { ref: 'ref_ab_2', value: ['x'] }]);
        await browser.fill('ref_ab_4', 'v');
        await browser.form_fill({ fields: [{ ref: 'ref_ab_5', value: 'w' }] });
        await browser.setViewport(1920, 1080);
        const shot = await browser.screenshot();
        const sel = 'h1';
        const fromFn = await browser.eval((s) => document.querySelector(s).textContent, sel);
        const noArg = await browser.eval(async () => document.title);
        const methods = { pick(s) { return s; } };
        const shorthand = await browser.eval(methods.pick, 'x');
        const expression = await browser.evaluate('document.title', { timeoutMs: 100 });
        let cut;
        try { await browser.eval('huge()'); } catch (e) { cut = e.message; }
        const allowed = await browser.eval('huge()', { allowTruncated: true });
        const text = await browser.text();
        const read = await browser.readPage({ maxItems: 5, filter: 'viewport' });
        const saveRef = read.ref('button', 'Save');
        const saveByPattern = read.ref('button', /^Sa/);
        let missingRef;
        try { read.ref('button', 'Cancel'); } catch (e) { missingRef = e.message; }
        const ready = await browser.waitFor({ text: 'Done' }, { timeoutMs: 300 });
        let timedOut;
        try { await browser.waitFor({ text: 'never' }); } catch (e) { timedOut = e.message; }
        const tabText = await browser.tab(2).text();
        const activated = await browser.tab(1).activate();
        const tabs = await browser.tabs();
        let badArg;
        try { await browser.eval((x) => x, () => 1); } catch (e) { badArg = e.message; }
        const rawTool = await browser({ action: 'back' });
        const closed = await browser.close();
        const described = tools.describe('browser');
        const [hit] = tools.search('browser').results;
        return {
            navigated, raw: raw.result, shot, fromFn, noArg, shorthand, expression, cut, allowed,
            text, read, saveRef, saveByPattern, missingRef, ready, timedOut, tabText, activated: activated.result, tabs, badArg,
            rawTool, closed: closed === undefined,
            declares: described.declaration.includes('interface Page'),
            signature: hit.signature,
        };
        "#,
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();
    let v = &exec.value;
    assert_eq!(
        v["navigated"],
        json!({
            "result": "did navigate",
            "url": "https://shop.example/",
            "title": "Shop",
            "elements": ["button \"Save\" [ref_ab_1]"],
            "moreElements": 3,
            "openedTabs": ["https://other.example/"],
        })
    );
    assert_eq!(v["raw"], "did navigate");
    assert_eq!(v["shot"]["result"], "did screenshot");
    // The transform prints the source again, so only its shape is fixed.
    let script = |key: &str| v[key]["script"].as_str().unwrap().to_owned();
    assert!(
        script("fromFn").contains("document.querySelector(s).textContent")
            && script("fromFn").ends_with(r#")("h1")"#),
        "{v}"
    );
    assert!(
        script("noArg").starts_with("(async") && script("noArg").ends_with(")()"),
        "{v}"
    );
    assert!(
        script("shorthand").starts_with("(function pick(s)")
            && script("shorthand").ends_with(r#")("x")"#),
        "{v}"
    );
    assert_eq!(v["expression"]["script"], "document.title");
    // The page's own keys are not renamed.
    assert_eq!(v["expression"]["page_key"], 1);
    assert!(
        v["cut"].as_str().unwrap().contains("the value is too big")
            && v["cut"].as_str().unwrap().contains("allowTruncated"),
        "{v}"
    );
    assert_eq!(v["allowed"], Value::Null);
    assert_eq!(v["text"], "the page");
    assert_eq!(
        v["read"],
        json!({
            "elements": ["button \"Save\" [ref_ab_1]"],
            "truncated": true,
            "nextCursor": "c1",
            "url": "https://shop.example/",
            "title": "Shop",
        })
    );
    assert_eq!(v["saveRef"], "ref_ab_1");
    assert_eq!(v["saveByPattern"], "ref_ab_1");
    assert_eq!(
        v["missingRef"],
        r#"browser.readPage().ref: no button named "Cancel"; button names on the page: "Save""#
    );
    assert_eq!(
        v["ready"],
        json!({ "state": "ready", "timedOut": false, "elapsedMs": 12, "matched": true })
    );
    assert!(
        v["timedOut"]
            .as_str()
            .unwrap()
            .contains("not ready after 300 ms"),
        "{v}"
    );
    assert_eq!(v["tabText"], "the page");
    assert_eq!(v["activated"], "did tab");
    assert_eq!(
        v["tabs"],
        json!([{ "index": 0, "url": "https://shop.example/", "current": true }])
    );
    assert!(
        v["badArg"].as_str().unwrap().contains("arg must be JSON"),
        "{v}"
    );
    // The raw tool's value, as it is.
    assert_eq!(v["rawTool"]["more_elements"], 3);
    assert_eq!(v["closed"], true);
    assert_eq!(v["declares"], true);
    assert!(
        v["signature"]
            .as_str()
            .unwrap()
            .starts_with("browser.navigate(url)"),
        "{v}"
    );

    let calls = host.calls.lock().unwrap().clone();
    // Every page method names this script run as its owner, so the browser can
    // refuse a tab another caller moved; the raw tool and session-wide calls
    // carry none.
    let owners: std::collections::HashSet<&str> =
        calls.iter().filter_map(|c| c["owner"].as_str()).collect();
    assert_eq!(owners.len(), 1, "{calls:?}");
    assert!(
        owners.iter().all(|o| o.starts_with("script-")),
        "{owners:?}"
    );
    for unowned in ["tabs", "close", "back"] {
        assert!(
            calls
                .iter()
                .filter(|c| c["action"] == unowned)
                .all(|c| c.get("owner").is_none()),
            "{unowned}: {calls:?}"
        );
    }
    let calls: Vec<Value> = calls
        .into_iter()
        .map(|mut c| {
            c.as_object_mut().unwrap().remove("owner");
            c
        })
        .collect();
    let expected = [
        json!({ "action": "navigate", "url": "https://shop.example/", "wait_for": { "text": "Cart" }, "fresh_profile": true, "screenshot": false }),
        json!({ "action": "navigate", "url": "https://raw.example/", "screenshot": false }),
        json!({ "action": "click", "ref": "ref_ab_1", "screenshot": false }),
        json!({ "action": "click", "x": 5, "y": 6, "button": "right", "screenshot": false }),
        json!({ "action": "click", "x": 1, "y": 2, "screenshot": false }),
        json!({ "action": "move", "ref": "ref_ab_1", "screenshot": false }),
        json!({ "action": "type", "ref": "ref_ab_2", "text": "hi", "screenshot": false }),
        json!({ "action": "type", "ref": "ref_ab_3", "text": "hello", "screenshot": false }),
        json!({ "action": "key", "keys": "Enter", "screenshot": false }),
        json!({ "action": "scroll", "delta_y": 500, "screenshot": false }),
        json!({ "action": "scroll", "delta_y": -100, "x": 3, "y": 4, "screenshot": false }),
        json!({ "action": "form_fill", "fields": [{ "ref": "ref_ab_1", "value": "a" }, { "ref": "ref_ab_2", "value": true }], "screenshot": false }),
        json!({ "action": "form_fill", "fields": [{ "ref": "ref_ab_1", "value": "b" }, { "ref": "ref_ab_2", "value": ["x"] }], "screenshot": false }),
        json!({ "action": "form_input", "ref": "ref_ab_4", "value": "v", "screenshot": false }),
        json!({ "action": "form_fill", "fields": [{ "ref": "ref_ab_5", "value": "w" }], "screenshot": false }),
        json!({ "action": "set_viewport", "viewport": "1920x1080", "screenshot": false }),
        json!({ "action": "screenshot" }),
    ];
    assert_eq!(&calls[..expected.len()], &expected[..]);
    let rest = &calls[expected.len()..];
    assert_eq!(
        rest[3],
        json!({ "action": "eval", "script": "document.title", "timeout_ms": 100 })
    );
    assert_eq!(rest[6], json!({ "action": "text" }));
    assert_eq!(
        rest[7],
        json!({ "action": "read_page", "max_items": 5, "filter": "viewport" })
    );
    assert_eq!(
        rest[8],
        json!({ "action": "eval", "script": "undefined", "wait_for": { "text": "Done" }, "timeout_ms": 300 })
    );
    assert_eq!(rest[10], json!({ "action": "text", "tab": 2 }));
    assert_eq!(
        rest[11],
        json!({ "action": "tab", "index": 1, "screenshot": false })
    );
    assert_eq!(rest[12], json!({ "action": "tabs" }));
    // The rejected eval never reached the tool.
    assert_eq!(rest[13], json!({ "action": "back" }));
    assert_eq!(rest[14], json!({ "action": "close" }));
    assert_eq!(rest.len(), 15);
}

/// A page condition as a function or `{js}`, and a tab of the script's own
/// that every later call through it is scoped to.
#[tokio::test]
async fn browser_waits_for_page_conditions_and_opens_a_tab_of_its_own() {
    let host = Arc::new(FakeBrowser {
        calls: Mutex::default(),
    });
    let exec = execute(
        r#"
        const byFn = await browser.waitFor(() => window.g_listviews?.items, { timeoutMs: 500 });
        const byJs = await browser.waitFor({ js: 'window.ready' });
        let bad;
        try { await browser.waitFor('Done'); } catch (e) { bad = e.message; }
        const own = await browser.newTab('https://own.example/');
        const text = await own.text();
        return { byFn: byFn.state, byJs: byJs.state, bad, text, describes: describe('browser').includes('newTab') };
        "#,
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();
    let v = &exec.value;
    assert_eq!(v["byFn"], "ready");
    assert_eq!(v["byJs"], "ready");
    assert!(v["bad"].as_str().unwrap().contains("{js}"), "{v}");
    assert_eq!(v["text"], "the page");
    assert_eq!(v["describes"], true, "{v}");
    let calls = host.calls.lock().unwrap().clone();
    // The function crosses as its (transpiled) source, called.
    let js = calls[0]["wait_for"]["js"].as_str().unwrap();
    assert!(
        js.starts_with("((") && js.contains("window.g_listviews?.items") && js.ends_with(")()"),
        "{js}"
    );
    assert_eq!(calls[1]["wait_for"], json!({ "js": "window.ready" }));
    assert_eq!(calls[2], json!({ "action": "new_tab" }));
    assert_eq!(calls[3]["action"], "navigate");
    assert_eq!(calls[3]["tab"], 3);
    assert_eq!(calls[4]["action"], "text");
    assert_eq!(calls[4]["tab"], 3);
    assert_eq!(calls.len(), 5);
}

#[cfg(unix)]
#[tokio::test]
async fn commits_a_scripts_commands_made_reach_its_presentation() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let registry = tools::builtin();
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    // Two repositories, so two commits can run at once: the first called
    // waits for the second to have committed, so it settles second, and still
    // comes first.
    let source = r#"
        const git = 'GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null git -c user.name=Ada -c user.email=ada@example.com';
        const init = (repo) => 'mkdir ' + repo + ' && cd ' + repo + ' && GIT_CONFIG_GLOBAL=/dev/null git init -q -b main';
        await bash('GIT_CONFIG_GLOBAL=/dev/null git init -q --bare remote.git');
        await bash(init('one') + ' && git remote add origin ../remote.git');
        await bash("cd one && printf one > a.txt && git add a.txt && " + git + " commit -q -m 'Quiet' && git push -q -u origin main");
        await bash(init('two'));
        await Promise.all([
            bash("cd one && while [ ! -e ../two-done ]; do sleep 0.01; done && printf two > b.txt && git add b.txt && " + git + " commit -m 'Slow first'"),
            bash("cd two && printf x > x.txt && git add x.txt && " + git + " commit -m 'Fast second' && touch ../two-done"),
        ]);
        await bash("cd two && printf y > y.txt && git add y.txt && " + git + " commit -m 'Last'");
        return 'ok';
    "#;
    let spec: Script = serde_json::from_value(json!({"steps": [
        {"calls": [{"id": "s", "name": "script", "args": json!({ "source": source }).to_string()}]},
        {"text": "done"}
    ]}))
    .unwrap();
    let mut agent = Agent::new(Arc::new(Mock::new(spec)), registry, ToolCtx { cwd });
    let (tx, mut rx) = bruh_core::event::channel();
    agent.run("commit", &tx).await.unwrap();
    drop(tx);
    let mut shown = None;
    while let Ok(event) = rx.try_recv() {
        if let bruh_core::Event::ToolEnd {
            presentation: Some(ToolPresentation::CodeExecution(exec)),
            ..
        } = event
        {
            shown = Some(exec);
        }
    }
    let exec = shown.expect("the script is presented");
    // `-q` prints no summary line, and git's reflog still names that commit;
    // they come in call order, not the order they finished.
    let subjects: Vec<_> = exec.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, ["Quiet", "Slow first", "Fast second", "Last"]);
    assert_eq!(exec.commits[1].files[0].path, "b.txt");
    // Its push reaches the script's presentation too, naming that commit.
    let [push] = exec.pushes.as_slice() else {
        panic!("one push: {:?}", exec.pushes)
    };
    assert_eq!((push.remote.as_str(), push.branch.as_str()), ("origin", "main"));
    assert_eq!(push.commits, std::slice::from_ref(&exec.commits[0].hash));
}

#[cfg(unix)]
#[tokio::test]
async fn a_scripts_test_runs_reach_its_presentation_in_call_order() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let registry = tools::builtin();
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    // Two runs at once: the first called waits for the second to finish, and
    // still comes first.
    let source = r#"
        const run = (n, wait) => bash(
            "cargo() { " + wait + "echo 'test result: ok. " + n + " passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s'; }; cargo test"
        );
        await Promise.all([
            run(1, "while [ ! -e second-done ]; do sleep 0.01; done; "),
            run(2, "").then(() => bash('touch second-done')),
        ]);
        await run(3, "");
        return 'ok';
    "#;
    let spec: Script = serde_json::from_value(json!({"steps": [
        {"calls": [{"id": "s", "name": "script", "args": json!({ "source": source }).to_string()}]},
        {"text": "done"}
    ]}))
    .unwrap();
    let mut agent = Agent::new(Arc::new(Mock::new(spec)), registry, ToolCtx { cwd });
    let (tx, mut rx) = bruh_core::event::channel();
    agent.run("test", &tx).await.unwrap();
    drop(tx);
    let mut shown = None;
    while let Ok(event) = rx.try_recv() {
        if let bruh_core::Event::ToolEnd {
            presentation: Some(ToolPresentation::CodeExecution(exec)),
            ..
        } = event
        {
            shown = Some(exec);
        }
    }
    let exec = shown.expect("the script is presented");
    let passed: Vec<_> = exec.tests.iter().map(|report| report.passed).collect();
    assert_eq!(passed, [1, 2, 3]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_scripts_activity_reaches_its_presentation() {
    use bruh_core::tool::ActivityKind;
    use bruh_shell::Action;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let registry = tools::builtin();
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    let source = r#"
        import { readFileSync, writeFileSync } from 'node:fs';
        writeFileSync('a.txt', 'hello\n');
        readFileSync('a.txt', 'utf8');
        readFileSync('a.txt', 'utf8');
        await bash('cat a.txt');
        await bash('ls');
        await bash('exit 3');
        const git = 'GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null git -c user.name=Ada -c user.email=ada@example.com';
        await bash('git init -q -b main && git add a.txt && ' + git + " commit -q -m 'First'");
        return 'ok';
    "#;
    let spec: Script = serde_json::from_value(json!({"steps": [
        {"calls": [{"id": "s", "name": "script", "args": json!({ "source": source }).to_string()}]},
        {"text": "done"}
    ]}))
    .unwrap();
    let mut agent = Agent::new(Arc::new(Mock::new(spec)), registry, ToolCtx { cwd });
    let (tx, mut rx) = bruh_core::event::channel();
    agent.run("activity", &tx).await.unwrap();
    drop(tx);
    let mut shown = None;
    while let Ok(event) = rx.try_recv() {
        if let bruh_core::Event::ToolEnd {
            presentation: Some(ToolPresentation::CodeExecution(exec)),
            ..
        } = event
        {
            shown = Some(exec);
        }
    }
    let exec = shown.expect("the script is presented");
    let activity = exec.activity.as_ref().expect("its activity");
    let kinds: Vec<_> = activity.groups.iter().map(|g| g.kind).collect();
    assert_eq!(
        kinds,
        [
            ActivityKind::Edit,
            ActivityKind::Explore,
            ActivityKind::Command,
            ActivityKind::Commit
        ],
        "{activity:#?}"
    );
    // Every call is in a group, each itemized one once.
    let calls: usize = activity.groups.iter().map(|g| g.calls).sum();
    assert_eq!(calls, exec.calls.len() + exec.omitted.calls);
    let mut itemized: Vec<_> = activity
        .groups
        .iter()
        .flat_map(|g| g.itemized.clone())
        .collect();
    itemized.sort_unstable();
    assert_eq!(itemized, (0..exec.calls.len()).collect::<Vec<_>>());
    // Two reads of one file through fs, then the shell's: the file's
    // internals fold into the read they make, and the same read again adds
    // nothing.
    let explore = &activity.groups[1];
    let reads: Vec<_> = explore
        .explore
        .iter()
        .map(|item| match &item.action {
            Action::Read { path, .. } => path.as_str(),
            Action::List { .. } => "(listing)",
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(reads, ["a.txt", "(listing)"]);
    let first = explore.explore[0].call.expect("itemized");
    assert_eq!(exec.calls[first].name, "fs.open");
    let command = &activity.groups[2];
    assert_eq!((command.calls, command.failed), (1, 1));
    assert_eq!(command.commands[0].command, "exit 3");
    assert_eq!(command.commands[0].exit, Some(3));
    let commit = &activity.groups[3];
    assert_eq!(commit.calls, 1);
    assert_eq!(exec.calls[commit.itemized[0]].name, "bash");
    assert_eq!(exec.commits.len(), 1);
}

/// Run one script as the only step of a mock agent over `registry`.
async fn run_script(registry: &bruh_core::Registry, cwd: &std::path::Path, source: &str) {
    let script_spec: Script = serde_json::from_value(json!({
        "steps": [
            { "calls": [{ "id": "call-1", "name": "script", "args": json!({ "source": source }).to_string() }] },
            { "text": "done" }
        ]
    }))
    .unwrap();
    let mut agent = Agent::new(
        Arc::new(Mock::new(script_spec)),
        registry.clone(),
        ToolCtx {
            cwd: cwd.to_path_buf(),
        },
    );
    let (tx, _rx) = bruh_core::event::channel();
    agent.run("Run it.", &tx).await.unwrap();
}

/// `edit(path, patch)` and `edit(patch)` send a patch body when the edit
/// strategy takes one; with `exact` they reject, and `describe('edit')` and
/// the pointer follow the strategy.
#[tokio::test]
async fn edit_takes_patch_bodies_only_under_a_strategy_that_accepts_them() {
    use bruh_core::tool::{BuiltinSettings, ToolSettings};
    use bruh_core::tools::{EditStrategy, WriteExisting};
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    std::fs::write(cwd.join("a.py"), "x = 1\ny = 2\n").unwrap();
    std::fs::write(cwd.join("b.py"), "z = 3\n").unwrap();
    let registry = tools::builtin();
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    let settings = |edit| ToolSettings {
        exposure: ExposurePolicy::DirectOnly(["script"].into_iter().map(String::from).collect()),
        builtins: BuiltinSettings {
            edit,
            write: WriteExisting::Warn,
            ..BuiltinSettings::default()
        },
    };
    let (policy, publisher) = bruh_core::managed::channel(settings(EditStrategy::ExactFeedback));
    registry.set_exposure_policy(policy);
    let pointer = registry.specs()[0].description.clone();
    assert!(
        pointer.contains("edit(path, patch) and edit(patch)"),
        "{pointer}"
    );

    run_script(
        &registry,
        &cwd,
        r#"
        const one = await edit('a.py', '*** Begin Patch\n*** Update File: a.py\n@@\n-x = 1\n+x = 10\n*** End Patch');
        const two = await edit('*** Begin Patch\n*** Update File: a.py\n y = 2\n+w = 4\n*** Update File: b.py\n-z = 3\n+z = 30\n*** End Patch');
        const blocks = await edit('b.py', '<<<<<<< SEARCH\nz = 30\n=======\nz = 300\n>>>>>>> REPLACE\n');
        await write.json('out.json', { one, two, blocks, doc: describe('edit') });
        "#,
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(cwd.join("a.py")).unwrap(),
        "x = 10\ny = 2\nw = 4\n"
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("b.py")).unwrap(),
        "z = 300\n"
    );
    let out: Value =
        serde_json::from_str(&std::fs::read_to_string(cwd.join("out.json")).unwrap()).unwrap();
    assert!(out["one"].as_str().unwrap().contains("1\tx = 10"), "{out}");
    assert!(
        out["doc"].as_str().unwrap().contains("edit(path, patch)"),
        "{out}"
    );

    publisher.replace(settings(EditStrategy::Exact));
    let pointer = registry.specs()[0].description.clone();
    assert!(!pointer.contains("edit(patch)"), "{pointer}");
    assert!(
        pointer.contains("edit(): Replace exact strings in a file."),
        "{pointer}"
    );
    run_script(
        &registry,
        &cwd,
        r#"
        let refused = null;
        try {
            await edit('a.py', '*** Begin Patch\n*** Update File: a.py\n-y = 2\n+y = 20\n*** End Patch');
        } catch (err) {
            refused = err.message;
        }
        const plain = await edit('a.py', 'y = 2', 'y = 20');
        await write.json('out.json', { refused, plain, doc: describe('edit') });
        "#,
    )
    .await;
    let out: Value =
        serde_json::from_str(&std::fs::read_to_string(cwd.join("out.json")).unwrap()).unwrap();
    assert!(
        out["refused"]
            .as_str()
            .unwrap()
            .contains("not a patch body"),
        "{out}"
    );
    assert_eq!(out["plain"].as_str().unwrap().lines().count(), 1, "{out}");
    assert!(!out["doc"].as_str().unwrap().contains("patch"), "{out}");
    assert_eq!(
        std::fs::read_to_string(cwd.join("a.py")).unwrap(),
        "x = 10\ny = 20\nw = 4\n"
    );
}
