use super::*;
use serde_json::json;
use std::sync::atomic::AtomicUsize;
struct Fake {
    calls: AtomicUsize,
    barrier: Option<Arc<tokio::sync::Barrier>>,
}
#[async_trait::async_trait]
impl Host for Fake {
    fn operations(&self) -> Vec<Operation> {
        vec![Operation {
            name: "echo".into(),
            description: "Echo".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
            mcp: None,
        }]
    }
    async fn call(&self, _: &str, args: Value) -> Result<Value, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(barrier) = &self.barrier {
            barrier.wait().await;
        }
        Ok(args)
    }
}
fn host() -> Arc<Fake> {
    Arc::new(Fake {
        calls: AtomicUsize::new(0),
        barrier: None,
    })
}
async fn eval(source: &str) -> Result<Execution, ScriptError> {
    execute(source, host(), Limits::default()).await
}
#[tokio::test]
async fn repeated_entry_source_still_runs_in_fresh_realms() {
    for _ in 0..2 {
        assert_eq!(
            eval(transform::CACHE_TEST_SOURCE).await.unwrap().value,
            json!(1)
        );
    }
    assert_eq!(transform::CACHE_TEST_TRANSPILES.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn task_handles_remain_owner_checked_through_typescript_calls() {
    use bruh_core::task::{State, Tasks};
    use bruh_core::tool::{Tool, ToolCtx, ToolOut};
    use bruh_core::tools::TasksTool;
    struct TaskHost(TasksTool);
    #[async_trait::async_trait]
    impl Host for TaskHost {
        fn operations(&self) -> Vec<Operation> {
            let definition = self.0.definition();
            vec![Operation {
                name: definition.name,
                description: definition.description,
                input_schema: definition.parameters,
                output_schema: None,
                mcp: None,
            }]
        }
        async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            assert_eq!(name, "tasks");
            let out = self.0.run(args, &ToolCtx { cwd: ".".into() }).await;
            let done = match out {
                ToolOut::Done(done) => done,
                ToolOut::Deferred(work) => work.await,
            };
            Ok(json!({"text": done.text, "is_error": done.is_error}))
        }
    }
    let source = Arc::new(TaskHost(TasksTool(Tasks::new())));
    let fork = Arc::new(TaskHost(TasksTool(Tasks::new())));
    assert_eq!(
        source.0.0.spawn("bash", "source", std::future::pending()),
        1
    );
    assert_eq!(fork.0.0.spawn("bash", "fork", std::future::pending()), 1);
    let source_handle = source.0.0.public_id(1);
    let fork_handle = fork.0.0.public_id(1);
    for (host, foreign) in [(&fork, &source_handle), (&source, &fork_handle)] {
        let program = format!(
            r#"
            import {{tools}} from 'bruh';
            const foreign = {};
            for (const action of ['collect', 'cancel']) {{
                const rejected = await tools.tasks({{action, id:foreign}});
                if (!rejected.is_error || !rejected.text.includes('different or expired')) throw new Error('foreign owner accepted');
                const legacy = await tools.call('tasks', {{action, id:'1'}});
                if (!legacy.is_error || !legacy.text.includes('legacy numeric')) throw new Error('legacy string accepted');
            }}
            let numericRejected = false;
            try {{ await tools.call('tasks', {{action:'cancel', id:1}}); }} catch {{ numericRejected = true; }}
            export default numericRejected;
        "#,
            json!(foreign)
        );
        let result = execute(&program, host.clone(), Limits::default())
            .await
            .unwrap();
        assert_eq!(result.value, json!(true));
        assert!(matches!(
            host.0.0.state(1),
            Some(State::Queued | State::Running)
        ));
    }
    for (host, handle) in [(&source, &source_handle), (&fork, &fork_handle)] {
        let program = format!(
            "import {{tools}} from 'bruh'; export default await tools.tasks({{action:'cancel', id:{}}});",
            json!(handle)
        );
        let result = execute(&program, host.clone(), Limits::default())
            .await
            .unwrap();
        assert_eq!(result.value["is_error"], false);
        assert_eq!(host.0.0.state(1), Some(State::Cancelled));
    }
}

#[tokio::test]
async fn typescript_and_top_level_await() {
    let result=eval("import {tools} from 'bruh'; interface A { n:number }; const x:A=await tools.echo({n:4}); export default x.n+2;").await.unwrap();
    assert_eq!(result.value, json!(6));
}
#[tokio::test]
async fn immediates_do_not_starve_a_ready_host_response() {
    let execution = execute(
        r#"
        let done = false;
        function tick() { if (!done) setImmediate(tick); }
        const reply = await new Promise((resolve, reject) => setImmediate(() => {
            tick();
            tools.echo({value: 42}).then(resolve, reject);
        }));
        done = true;
        return reply.value;
        "#,
        host(),
        Limits {
            wall_time: Duration::from_secs(10),
            ..Limits::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(execution.value, json!(42));
}

#[tokio::test]
async fn parallel_calls_really_overlap() {
    let host = Arc::new(Fake {
        calls: AtomicUsize::new(0),
        barrier: Some(Arc::new(tokio::sync::Barrier::new(2))),
    });
    let result=execute("import {tools} from 'bruh'; export default await Promise.all([tools.echo({a:1}),tools.echo({a:2})]);",host,Limits::default()).await.unwrap();
    assert_eq!(result.value, json!([{"a":1},{"a":2}]));
}
#[tokio::test]
async fn ts_semantics_not_text_stripping() {
    assert_eq!(eval("enum E {A=2,B}; const f=(x:number=E.B):number=>x*2; export default {s:'x:number',r:/a:b/.test('a:b'),v:f()};").await.unwrap().value,json!({"s":"x:number","r":true,"v":6}));
    assert_eq!(
        eval("const x:number='not checked' as unknown as number; export default x;")
            .await
            .unwrap()
            .value,
        json!("not checked")
    );
}
#[tokio::test]
async fn unsupported_imports_rejected_before_effects() {
    for source in [
        "import {tools} from 'bruh'; tools.echo({}); import 'left-pad';",
        "import type {T} from 'other'; export default 1",
        "export default import('https://example.com/remote.ts')",
        "@decorator class A {}",
        "export * from 'unsupported-package'",
        "export default <div/>;",
    ] {
        let host = host();
        assert!(
            execute(source, host.clone(), Limits::default())
                .await
                .is_err(),
            "{source}"
        );
        assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    }
}
#[tokio::test]
async fn any_result_serializes() {
    for (source, expected) in [
        ("export default 1n", json!("1")),
        (
            "const a:any={};a.a=a;export default a",
            json!({"a": "[Circular]"}),
        ),
        ("const s={};export default [s,s]", json!([{}, {}])),
        ("export default {x:undefined,f(){}}", json!({})),
        ("export default NaN", Value::Null),
        (
            "export default new Date(0)",
            json!("1970-01-01T00:00:00.000Z"),
        ),
        ("export default [,1,()=>2]", json!([null, 1, null])),
        ("export default {get x(){return 1}}", json!({"x": 1})),
        (
            "export default {get x(){throw 'no'}}",
            json!({"x": "[getter threw: no]"}),
        ),
        ("export default new Map([['a',1]])", json!({"a": 1})),
        ("export default new Map([[1,2]])", json!([[1, 2]])),
        ("export default new Set([1,1,2])", json!([1, 2])),
        (
            "export default new Uint8Array([1,2])",
            json!({"type": "Buffer", "data": [1, 2]}),
        ),
        (
            "const e:any=new TypeError('bad');e.code='E';export default {name:e.name,message:e.message,code:e.code}",
            json!({"name": "TypeError", "message": "bad", "code": "E"}),
        ),
        ("export default 'plain text'", json!("plain text")),
    ] {
        let execution = eval(source).await.unwrap();
        assert!(execution.returned, "{source}");
        assert_eq!(execution.value, expected, "{source}");
    }
    let error = eval("export default new RangeError('r')")
        .await
        .unwrap()
        .value;
    assert_eq!(error["name"], "RangeError");
    assert_eq!(error["message"], "r");
    assert!(error["stack"].is_string());
    for source in [
        "const nothing=1;",
        "export default undefined",
        "export default ()=>1",
    ] {
        let execution = eval(source).await.unwrap();
        assert!(!execution.returned, "{source}");
        assert_eq!(execution.value, Value::Null);
        assert_eq!(execution.text(), "(no output)");
    }
}
#[tokio::test]
async fn an_unknown_tool_is_named_with_the_way_to_find_one() {
    let value = eval("import {tools} from 'bruh'; try { await tools.call('glob', {}) } catch (e) { return [e instanceof TypeError, e.message] }")
        .await
        .unwrap()
        .value;
    assert_eq!(
        value,
        json!([
            false,
            "unknown tool 'glob'; tools.search('glob') finds tools by name"
        ])
    );
}
#[tokio::test]
async fn the_model_reads_logs_then_the_result_as_text() {
    let execution = eval("console.log('found', {n: 2}); return 'a\\nb'")
        .await
        .unwrap();
    assert_eq!(execution.text(), "found { n: 2 }\na\nb");
    let execution = eval("return {a: [1]}").await.unwrap();
    assert_eq!(execution.text(), "a:\n  - 1");
}
#[tokio::test]
async fn bounded_output_and_logs() {
    let limits = Limits {
        log_bytes: 8,
        output_bytes: 16,
        ..Limits::default()
    };
    let result = execute(
        "console.log('abcdefgh'); console.log('ignored'); export default 1",
        host(),
        limits.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.logs, vec!["abcd"]);
    // Too large to return: the error names the limit and the size, and the
    // whole result waits in a file the model can read instead.
    let error = execute("export default 'x'.repeat(20)", host(), limits)
        .await
        .unwrap_err()
        .to_string();
    let (head, path) = error
        .split_once("; output stored in ")
        .unwrap_or_else(|| panic!("{error}"));
    assert_eq!(head, "result byte limit of 16 bytes exceeded (22 bytes)");
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        format!("\"{}\"", "x".repeat(20))
    );
    std::fs::remove_file(path).unwrap();
}
/// A host that owns a session scratchpad.
struct Scratch {
    inner: Arc<Fake>,
    scratchpad: std::path::PathBuf,
}
#[async_trait::async_trait]
impl Host for Scratch {
    fn operations(&self) -> Vec<Operation> {
        self.inner.operations()
    }
    /// `{repeat: n}` answers n `y`s: a result larger than its arguments.
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        match args["repeat"].as_u64() {
            Some(n) => Ok(Value::String("y".repeat(n as usize))),
            None => self.inner.call(name, args).await,
        }
    }
    fn scratchpad(&self) -> Option<std::path::PathBuf> {
        Some(self.scratchpad.clone())
    }
}
/// An owner-only scratchpad, as the session creates it.
fn scratchpad(dir: &tempfile::TempDir) -> std::path::PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let path = dir.path().join("scratch");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .unwrap();
    path
}
fn small() -> Limits {
    Limits {
        output_bytes: 16,
        ..Limits::default()
    }
}
/// `(message, stored path)` of an over-limit error that stored its output.
fn stored(error: ScriptError) -> (String, std::path::PathBuf) {
    let error = error.to_string();
    let (head, path) = error
        .split_once("; output stored in ")
        .unwrap_or_else(|| panic!("{error}"));
    (head.to_string(), path.into())
}
#[tokio::test]
async fn an_oversized_result_is_stored_in_the_scratchpads_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let scratchpad = scratchpad(&dir);
    let host = Arc::new(Scratch {
        inner: host(),
        scratchpad: scratchpad.clone(),
    });
    let (head, path) = stored(
        execute("export default 'x'.repeat(20)", host, small())
            .await
            .unwrap_err(),
    );
    assert_eq!(head, "result byte limit of 16 bytes exceeded (22 bytes)");
    assert_eq!(path.parent().unwrap(), scratchpad.join("outputs"));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("\"{}\"", "x".repeat(20))
    );
}
#[tokio::test]
async fn an_oversized_host_result_names_its_limit_and_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Scratch {
        inner: host(),
        scratchpad: scratchpad(&dir),
    });
    let source = "import {tools} from 'bruh'; await tools.echo({repeat: 40}); export default 1";
    let (head, path) = stored(execute(source, host, small()).await.unwrap_err());
    assert_eq!(
        head,
        "host result byte limit of 16 bytes exceeded (42 bytes)"
    );
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        json!("y".repeat(40)).to_string()
    );
}
#[tokio::test]
async fn export_limits_name_the_limit_and_count_exports_in_the_size() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Scratch {
        inner: host(),
        scratchpad: scratchpad(&dir),
    });
    let (head, path) = stored(
        execute(
            "export const a = 'x'.repeat(20); export default 1",
            host.clone(),
            small(),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!(head, "export byte limit of 16 bytes exceeded (22 bytes)");
    let exports: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(exports, json!({"a": "x".repeat(20)}));
    // Every export is stored and counted, not only those up to the overflow.
    let (head, path) = stored(
        execute(
            "export const a = 'xx'; export const b = 'x'.repeat(20); export const c = 3; export default 1",
            host.clone(),
            small(),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!(head, "export byte limit of 16 bytes exceeded (27 bytes)");
    let exports: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(exports, json!({"a": "xx", "b": "x".repeat(20), "c": 3}));
    // Each fits alone; together they do not, and the size says so.
    let (head, path) = stored(
        execute(
            "export const a = 'xxxxxxxx'; export default 'yyyyyyyy'",
            host,
            small(),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!(
        head,
        "result with its exports byte limit of 16 bytes exceeded (20 bytes)"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "\"yyyyyyyy\"");
}
#[tokio::test]
async fn nodes_own_modules_load_by_import_and_require() {
    let value = eval(
        "import path from 'node:path'; import { join } from 'path'; const { basename } = require('node:path'); return [path.sep, join('a', 'b'), basename('/x/y.ts', '.ts')]",
    )
    .await
    .unwrap()
    .value;
    assert_eq!(value, json!(["/", "a/b", "y"]));
}
#[tokio::test]
async fn no_ambient_capabilities() {
    assert_eq!(
        eval("export default [typeof process,typeof require,typeof fetch,typeof setTimeout];")
            .await
            .unwrap()
            .value,
        // Node's globals and built-in modules are there; their effects are
        // host operations, gated like the tools. There is no network: fetch
        // exists, as Node code expects, and refuses.
        json!(["object", "function", "function", "function"])
    );
    assert_eq!(
        eval("export default await fetch('https://example.com').then(() => 'fetched', (e) => e.code);")
            .await
            .unwrap()
            .value,
        json!("ERR_ACCESS_DENIED")
    );
}
#[tokio::test]
async fn runaway_loops_and_jobs_interrupt() {
    for source in [
        "while(true){}",
        "await new Promise(()=>{});",
        "const run=()=>Promise.resolve().then(run);run();await new Promise(()=>{});",
    ] {
        let limits = Limits {
            wall_time: Duration::from_millis(100),
            ..Limits::default()
        };
        // The guard against a loop the wall time fails to stop; it also
        // covers the wait for an interpreter admission.
        tokio::time::timeout(Duration::from_secs(60), execute(source, host(), limits))
            .await
            .unwrap()
            .unwrap_err();
    }
}
#[tokio::test]
async fn unawaited_calls_settle() {
    let host = host();
    let result = execute(
        "import {tools} from 'bruh'; tools.echo({});export default 4",
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.value, json!(4));
    assert_eq!(host.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn long_call_sequences_run_and_only_time_stops_an_endless_one() {
    let host = host();
    let result = execute(
        "import {tools} from 'bruh'; let n = 0; for (let i = 0; i < 2000; i++) { await tools.echo({}); n++ } export default n",
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.value, json!(2000));
    assert_eq!(host.calls.load(Ordering::SeqCst), 2000);

    let limits = Limits {
        // Long enough to boot Node's library and pass the 128 itemized calls
        // in a debug build under parallel load.
        wall_time: Duration::from_secs(3),
        ..Limits::default()
    };
    let started = std::time::Instant::now();
    let error = tokio::time::timeout(
        Duration::from_secs(20),
        execute(
            "import {tools} from 'bruh'; for (;;) await tools.echo({});",
            host.clone(),
            limits,
        ),
    )
    .await
    .expect("the wall deadline stops a call loop")
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(error.to_string().contains("wall time"), "{error}");
    assert!(host.calls.load(Ordering::SeqCst) > 2128);
}
#[tokio::test]
async fn sdk_namespaces_are_globals_and_imports_still_work() {
    for source in [
        "export default await tools.echo({value: 1})",
        "import {tools} from 'bruh'; export default await tools.echo({value: 1})",
        // A module-scope binding shadows the global without error.
        "const tools = {echo: async () => 'own'}; export default await tools.echo()",
    ] {
        let result = execute(source, host(), Limits::default()).await.unwrap();
        assert!(
            result.value == json!({"value": 1}) || result.value == json!("own"),
            "{source}: {:?}",
            result.value
        );
    }
    // `self` stays import-only; built-ins are never replaced.
    let result = execute(
        "export default [typeof self, typeof JSON.stringify, typeof console.log]",
        host(),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.value, json!(["undefined", "function", "function"]));
}
#[tokio::test]
async fn a_top_level_return_is_the_result() {
    for (source, expected) in [
        ("return 42", json!(42)),
        (
            "const x = await tools.echo({value: 2});\nreturn x.value * 2",
            json!(4),
        ),
        (
            "import {tools} from 'bruh';\nif (true) { return 'early' }\nreturn 'late'",
            json!("early"),
        ),
        (
            "type T = {n: number};\nconst t: T = {n: 3};\nreturn t",
            json!({"n": 3}),
        ),
        // Nested returns alone do not make a top-level return.
        ("function f() { return 5 }\nexport default f()", json!(5)),
    ] {
        let result = execute(source, host(), Limits::default()).await.unwrap();
        assert_eq!(result.value, expected, "{source}");
    }
    let error = execute("return 1;\nexport const x = 2;", host(), Limits::default())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("cannot be combined with export"),
        "{error}"
    );
}
#[tokio::test]
async fn errors_in_returning_scripts_keep_authored_positions() {
    let error = execute(
        "const a = 1;\nthrow new Error('boom');\nreturn a",
        host(),
        Limits::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("script.ts:2:"), "{error}");
    let error = execute(
        "throw new Error('first'); return 1",
        host(),
        Limits::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    // `Error` in `throw new Error('first')`, as authored.
    // V8's format names no function for top-level code: `at script.ts:1:11`.
    assert!(error.contains("at script.ts:1:11\n"), "{error}");
}
#[tokio::test]
async fn calls_beyond_the_outstanding_bound_queue_instead_of_failing() {
    let host = host();
    let result = execute(
        "const all = await Promise.all(Array.from({length: 100}, (_, i) => tools.echo({value: i})));\nreturn all.map(r => r.value).reduce((a, b) => a + b, 0)",
        host.clone(),
        Limits {
            max_pending_calls: 4,
            ..Limits::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(result.value, json!(4950));
    assert_eq!(host.calls.load(Ordering::SeqCst), 100);
}
#[tokio::test]
async fn the_host_never_runs_more_than_the_outstanding_bound_at_once() {
    struct Counting {
        active: AtomicUsize,
        peak: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Host for Counting {
        fn operations(&self) -> Vec<Operation> {
            host().operations()
        }
        async fn call(&self, _: &str, args: Value) -> Result<Value, String> {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(2)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(args)
        }
    }
    let counting = Arc::new(Counting {
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    execute(
        "await Promise.all(Array.from({length: 40}, () => tools.echo({})))",
        counting.clone(),
        Limits {
            max_pending_calls: 3,
            ..Limits::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(counting.peak.load(Ordering::SeqCst), 3);
}
#[test]
fn queued_request_payload_budget_is_bounded_and_released() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    let make = |id| Request::Call {
        id,
        name: "echo".into(),
        args: json!({"value": "x".repeat(1024)}),
    };
    let budget = make(0).retained_bytes();
    let (requests, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let submitter = Submitter {
        open: Rc::new(Cell::new(true)),
        cancel: Arc::new(AtomicBool::new(false)),
        count: Rc::new(Cell::new(0)),
        pending: Rc::new(Cell::new(0)),
        max_calls: 100,
        max_pending: 1,
        in_flight: Cell::new(0),
        queued_bytes: Cell::new(0),
        max_queued_bytes: budget,
        queued: RefCell::new(std::collections::VecDeque::new()),
        requests,
    };
    assert_eq!(submitter.submit(make).unwrap(), 0);
    assert_eq!(submitter.submit(make).unwrap(), 1);
    assert_eq!(submitter.queued_bytes.get(), budget);
    assert!(submitter.submit(make).is_err());
    assert_eq!(submitter.count.get(), 2);
    assert_eq!(submitter.pending.get(), 2);
    assert!(matches!(
        receiver.try_recv().unwrap(),
        Request::Call { id: 0, .. }
    ));
    submitter.received();
    assert_eq!(submitter.queued_bytes.get(), 0);
    assert!(matches!(
        receiver.try_recv().unwrap(),
        Request::Call { id: 1, .. }
    ));
    assert_eq!(submitter.submit(make).unwrap(), 2);
    assert_eq!(submitter.queued_bytes.get(), budget);

    let process = Request::Process {
        id: 3,
        api: "execFileSync".into(),
        request: bruh_core::process_run::Request {
            file: "program".repeat(1024),
            args: vec!["arg".repeat(1024)],
            cwd: Some("directory".repeat(1024).into()),
            env: Some(vec![("KEY".into(), "value".repeat(1024))]),
            input: Some(vec![0; 16 * 1024]),
            timeout: None,
            kill_signal: 15,
            max_buffer: 1024,
        },
    };
    assert!(process.retained_bytes() > 40 * 1024);
    assert!(submitter.submit(|_| process).is_err());
    assert_eq!(submitter.count.get(), 3);
}

#[test]
fn stashed_responses_account_json_and_both_process_streams() {
    let value = Response::Value(Ok(json!({"value": "x".repeat(1024)})));
    let bytes = value.retained_bytes();
    let mut stash = ResponseStash::new(bytes);
    stash.push((0, value)).unwrap();
    assert_eq!(stash.bytes, bytes);
    stash.pop().unwrap();
    assert_eq!(stash.bytes, 0);
    let output = Response::Process(Ok(bruh_core::process_run::Output {
        stdout: vec![0; 512],
        stderr: vec![0; 768],
        ..Default::default()
    }));
    assert!(output.retained_bytes() >= 1280);
    let bytes = output.retained_bytes();
    let mut stash = ResponseStash::new(bytes);
    stash.push((1, output)).unwrap();
    assert_eq!(stash.bytes, bytes);
    assert!(stash.push((2, Response::Value(Ok(Value::Null)))).is_err());
    assert!(stash.overflow);
    stash.pop().unwrap();
    assert_eq!(stash.bytes, 0);
    // Overflow stays fatal even if the guest catches execSync's error.
    assert!(stash.push((3, Response::Value(Ok(Value::Null)))).is_err());
}

/// A host without streaming children refuses exec with an error the
/// callback receives, as a gate refusal does; nothing is thrown uncaught.
#[tokio::test]
async fn exec_on_a_host_without_children_reaches_the_callback() {
    let value = execute(
        "import {exec} from 'node:child_process'; return await new Promise(r => exec('true', (e) => r([e?.code, typeof e?.message])))",
        host(),
        Limits::default(),
    )
    .await
    .unwrap()
    .value;
    assert_eq!(value, json!(["ERR_ACCESS_DENIED", "string"]));
}

#[tokio::test]
async fn sync_wait_response_budget_is_fatal_even_when_caught() {
    struct LargeResponses;
    #[async_trait::async_trait]
    impl Host for LargeResponses {
        fn operations(&self) -> Vec<Operation> {
            host().operations()
        }
        async fn call(&self, _: &str, _: Value) -> Result<Value, String> {
            Ok(json!({"value": "x".repeat(64 * 1024)}))
        }
        async fn process(
            &self,
            api: &str,
            _: bruh_core::process_run::Request,
        ) -> Result<bruh_core::process_run::Output, String> {
            if api.ends_with("Sync") {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(bruh_core::process_run::Output {
                    status: Some(0),
                    ..Default::default()
                })
            } else {
                Ok(bruh_core::process_run::Output {
                    stdout: vec![b'x'; 64 * 1024],
                    stderr: vec![b'y'; 64 * 1024],
                    status: Some(0),
                    ..Default::default()
                })
            }
        }
    }
    // Node's exec streams through Host::spawn, whose output is bounded in
    // flight (a child blocks on its pipe), so only tool responses can pile up
    // in the stash.
    for call in ["tools.echo({})"] {
        let source = format!(
            "import {{exec, execSync}} from 'node:child_process'; for (let i = 0; i < 192; i++) {call}; try {{execSync('wait')}} catch {{}} return 'caught';"
        );
        let error = execute(
            source,
            Arc::new(LargeResponses),
            Limits {
                // Node's realm takes about 4.5 MiB; the responses below are 12 MiB.
                heap_bytes: 8 * 1024 * 1024,
                max_pending_calls: 2,
                wall_time: Duration::from_secs(2),
                ..Limits::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("stashed host response byte limit exceeded"),
            "{call}: {error}"
        );
    }
}

#[tokio::test]
async fn excessive_queued_payloads_fail_without_exhausting_the_guest_heap() {
    let result = execute(
        "const value = 'x'.repeat(256 * 1024); const calls = Array.from({length: 64}, () => tools.echo({value}).then(() => false, e => e.message.includes('queued host request byte limit'))); return (await Promise.all(calls)).some(Boolean)",
        host(),
        Limits { heap_bytes: 8 * 1024 * 1024, ..Limits::default() },
    ).await.unwrap();
    assert_eq!(result.value, json!(true));
}

#[tokio::test]
async fn returning_scripts_accept_hashbangs_and_keep_unicode_import_columns() {
    let result = eval("#!/usr/bin/env node\nreturn 42").await.unwrap();
    assert_eq!(result.value, json!(42));
    for binding in ["é", "𐐀"] {
        let source =
            format!("import {{tools as {binding}}} from 'bruh'; throw new Error('boom'); return 1");
        let column = source[..source.find("Error").unwrap()]
            .encode_utf16()
            .count()
            + 1;
        let error = eval(&source).await.unwrap_err().to_string();
        assert!(
            error.contains(&format!("at script.ts:1:{column}\n")),
            "{error}"
        );
    }
    let error = eval("import {\r tools as é\r} from 'bruh';\rthrow new Error('boom');\rreturn 1")
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("at script.ts:4:11\n"), "{error}");
    let error = eval("const x = 1; const x = 2; return x")
        .await
        .unwrap_err()
        .to_string();
    assert!(!error.contains("export default await"), "{error}");
    assert!(
        error.contains("const x = 1; const x = 2; return x"),
        "{error}"
    );
}

#[tokio::test]
async fn call_limit_errors_name_the_setting() {
    let error = execute(
        "import {tools} from 'bruh'; for (let i = 0; i < 4; i++) await tools.echo({});",
        host(),
        Limits {
            max_calls: 3,
            ..Limits::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("script.max_calls is 3"),
        "{error}"
    );
}
#[tokio::test]
async fn calls_and_source_are_bounded() {
    assert!(
        execute(
            "12345",
            host(),
            Limits {
                source: SourceLimits {
                    bytes: 4,
                    ..SourceLimits::default()
                },
                ..Limits::default()
            }
        )
        .await
        .is_err()
    );
    assert!(
        execute(
            "import {tools} from 'bruh';await tools.echo({})",
            host(),
            Limits {
                max_calls: 0,
                ..Limits::default()
            }
        )
        .await
        .is_err()
    );
}
#[tokio::test]
async fn substantial_scripts_are_accepted_by_default() {
    // Both the former 4096-character and 512-unit guards rejected this flat,
    // ordinary program long before the compiler saw it.
    let source = format!(
        "let total: number = 0;\n{}export default total;",
        "total += 1;\n".repeat(5000)
    );
    assert_eq!(eval(&source).await.unwrap().value, json!(5000));
    let source = format!("/*{}*/ export default 7;", "comment ".repeat(2000));
    assert_eq!(eval(&source).await.unwrap().value, json!(7));
}

#[test]
fn configurable_complexity_limits_are_inclusive_and_count_literal_contents() {
    for (source, limits, excessive) in [
        (
            " αβ ",
            SourceLimits {
                characters: 2,
                ..SourceLimits::default()
            },
            " αβγ ",
        ),
        (
            "alpha_1$ + beta",
            SourceLimits {
                lexical_units: 3,
                ..SourceLimits::default()
            },
            "alpha_1$ + beta;",
        ),
        (
            "({[]})",
            SourceLimits {
                delimiter_depth: 3,
                ..SourceLimits::default()
            },
            "({[()]})",
        ),
    ] {
        check_complexity(source, &limits).unwrap();
        let error = check_complexity(excessive, &limits).unwrap_err().0;
        assert!(error.contains(&format!("{} non-whitespace characters", limits.characters)));
        assert!(error.contains(&format!("{} lexical units", limits.lexical_units)));
        assert!(error.contains(&format!("{} delimiter depth", limits.delimiter_depth)));
        assert!(error.contains("script.source"));
    }
    let limits = SourceLimits {
        delimiter_depth: 2,
        ..SourceLimits::default()
    };
    for source in ["'((('", "/*(((*/", "/(((/", "`(((`"] {
        assert!(check_complexity(source, &limits).is_err(), "{source}");
    }
}

#[tokio::test]
async fn source_limits_reject_before_host_effects_and_report_effective_settings() {
    let source = "import {tools} from 'bruh'; await tools.echo({}); export default 'é';";
    for limits in [
        SourceLimits {
            bytes: source.len() - 1,
            ..SourceLimits::default()
        },
        SourceLimits {
            characters: 4,
            ..SourceLimits::default()
        },
        SourceLimits {
            lexical_units: 4,
            ..SourceLimits::default()
        },
        SourceLimits {
            delimiter_depth: 1,
            ..SourceLimits::default()
        },
    ] {
        let host = host();
        let error = execute(
            source,
            host.clone(),
            Limits {
                source: limits,
                ..Limits::default()
            },
        )
        .await
        .unwrap_err()
        .0;
        assert!(error.contains("source"), "{error}");
        assert!(error.contains("script.source"), "{error}");
        assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    }
    let limits = Limits {
        source: SourceLimits {
            bytes: source.len(),
            ..SourceLimits::default()
        },
        ..Limits::default()
    };
    assert_eq!(
        execute(source, host(), limits).await.unwrap().value,
        json!("é")
    );
}

#[tokio::test]
async fn rejection_does_not_forget_siblings() {
    let host = host();
    assert!(execute("import {tools} from 'bruh'; await Promise.all([Promise.reject(new Error('fail')),tools.echo({})]);",host.clone(),Limits::default()).await.is_err());
    assert_eq!(host.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn dropping_execution_cancels_pending_host() {
    struct Waiting {
        entered: Arc<tokio::sync::Notify>,
        dropped: Arc<AtomicBool>,
    }
    struct Mark(Arc<AtomicBool>);
    impl Drop for Mark {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    #[async_trait::async_trait]
    impl Host for Waiting {
        fn operations(&self) -> Vec<Operation> {
            host().operations()
        }
        async fn call(&self, _: &str, _: Value) -> Result<Value, String> {
            let _mark = Mark(self.dropped.clone());
            self.entered.notify_one();
            std::future::pending().await
        }
    }
    let entered = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(execute(
        "import {tools} from 'bruh';await tools.echo({})",
        Arc::new(Waiting {
            entered: entered.clone(),
            dropped: dropped.clone(),
        }),
        Limits::default(),
    ));
    entered.notified().await;
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while !dropped.load(Ordering::SeqCst) {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_wall_deadline_cancels_a_nested_call_in_flight() {
    struct Hung(Arc<AtomicBool>);
    struct Mark(Arc<AtomicBool>);
    impl Drop for Mark {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    #[async_trait::async_trait]
    impl Host for Hung {
        fn operations(&self) -> Vec<Operation> {
            host().operations()
        }
        async fn call(&self, _: &str, _: Value) -> Result<Value, String> {
            let _mark = Mark(self.0.clone());
            std::future::pending().await
        }
    }
    let dropped = Arc::new(AtomicBool::new(false));
    // The wall time outlasts the realm boot and the call's start, which a
    // debug build under load can take over a second to reach; the call must
    // be in flight when the deadline passes for there to be one to cancel.
    let error = tokio::time::timeout(
        Duration::from_secs(60),
        execute(
            "import {tools} from 'bruh';await tools.echo({})",
            Arc::new(Hung(dropped.clone())),
            Limits {
                wall_time: Duration::from_secs(3),
                ..Limits::default()
            },
        ),
    )
    .await
    .expect("the wall deadline ends a hung call")
    .unwrap_err();
    assert!(error.to_string().contains("wall time"), "{error}");
    // Owned host futures are aborted as the execution ends, not inline.
    tokio::time::timeout(Duration::from_secs(30), async {
        while !dropped.load(Ordering::SeqCst) {
            tokio::task::yield_now().await
        }
    })
    .await
    .expect("the hung call was cancelled");
}

#[tokio::test]
async fn cpu_bound_work_has_no_budget_but_the_wall_deadline() {
    let started = Instant::now();
    let result = execute(
        "let n = 0; const end = Date.now() + 6000; while (Date.now() < end) n++; export default n > 0",
        host(),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.value, json!(true));
    assert!(started.elapsed() >= Duration::from_secs(6));
}
#[tokio::test]
async fn waiting_completes() {
    struct Slow;
    #[async_trait::async_trait]
    impl Host for Slow {
        fn operations(&self) -> Vec<Operation> {
            host().operations()
        }
        async fn call(&self, _: &str, args: Value) -> Result<Value, String> {
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok(args)
        }
    }
    let result = execute(
        "import {tools} from 'bruh'; export default await tools.echo({a:1})",
        Arc::new(Slow),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.value, json!({"a":1}));
}
#[tokio::test]
async fn heap_limits_fail_cleanly() {
    let result = execute(
        "export default new Array(10000000).fill('x')",
        host(),
        Limits {
            heap_bytes: 2 * 1024 * 1024,
            ..Limits::default()
        },
    )
    .await;
    assert!(result.is_err());
}
#[tokio::test]
async fn heap_exhaustion_names_the_limit() {
    let error = execute(
        "const parts = []; for (;;) parts.push('€'.repeat(1 << 20));",
        host(),
        Limits {
            heap_bytes: 16 * 1024 * 1024,
            ..Limits::default()
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.starts_with("InternalError: out of memory"), "{error}");
    assert!(
        error.contains("script heap limit of 16 MiB (script.heap_bytes)"),
        "{error}"
    );
}
#[tokio::test]
async fn string_byte_length_does_not_copy_the_string() {
    // 32 MiB strings under a 64 MiB heap (Node's realm takes about 4.5 MiB):
    // a UTF-8 or UTF-16 copy of either would not fit beside it.
    let result = execute(
        "import {Buffer} from 'node:buffer'; \
         let s = '€'.repeat(16 << 20); const wide = Buffer.byteLength(s); s = null; \
         let t = 'é'.repeat(32 << 20); const latin1 = Buffer.byteLength(t); t = null; \
         return [wide, latin1, Buffer.byteLength('a€😀\\udc00\\ud800x')]",
        host(),
        Limits {
            heap_bytes: 64 * 1024 * 1024,
            ..Limits::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        result.value,
        json!([3 * (16 << 20), 2 * (32 << 20), 1 + 3 + 4 + 3 + 3 + 1])
    );
}
#[tokio::test]
async fn constructor_does_not_grant_ambient_authority() {
    assert_eq!(
        eval(
            "export default ({}).constructor.constructor('return typeof process + typeof fetch')();"
        )
        .await
        .unwrap()
        .value,
        json!("objectfunction")
    );
    assert!(
        eval("export default ({}).constructor.constructor('return import(\"left-pad\")')();")
            .await
            .is_err()
    );
}
#[tokio::test]
async fn action_aliases_derive_from_schema_and_preserve_routing() {
    struct Actions;
    #[async_trait::async_trait]
    impl Host for Actions {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "widgets".into(),
                description: "Manage widgets".into(),
                input_schema: json!({"type":"object","properties":{"action":{"enum":["make","remove"]},"name":{"type":"string"}},"required":["action","name"],"additionalProperties":false}),
                output_schema: Some(json!({"type":"object"})),
                mcp: None,
            }]
        }
        async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            assert_eq!(name, "widgets");
            Ok(args)
        }
    }
    let result=execute("import {widgets,tools} from 'bruh'; const op=tools.describe('widgets.make'); export default {result:await widgets.make({name:'hello'}),schema:tools.describe('widgets.make',{format:'schema'}).input_schema,typed:op.declaration.includes('widgets'),revision:op.catalog_revision.length};",Arc::new(Actions),Limits::default()).await.unwrap();
    assert_eq!(
        result.value["result"],
        json!({"action":"make","name":"hello"})
    );
    assert_eq!(result.value["schema"]["required"], json!(["name"]));
    assert_eq!(result.value["typed"], true);
    assert_eq!(result.value["revision"], 64);
    assert!(
        execute(
            "import {widgets} from 'bruh';await widgets.make({action:'remove',name:'x'})",
            Arc::new(Actions),
            Limits::default()
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn serialization_cannot_admit_effects_or_invoke_to_json() {
    let h = host();
    let value=execute("import {tools} from 'bruh'; const x={a:1};Object.defineProperty(x,'toJSON',{get(){throw new Error('must not invoke')}});export default x;",h.clone(),Limits::default()).await.unwrap();
    assert_eq!(value.value, json!({"a":1}));
    let value=execute("import {tools} from 'bruh';export default new Proxy({a:2},{ownKeys(x){tools.echo({});return Reflect.ownKeys(x)}})",h.clone(),Limits::default()).await.unwrap();
    assert_eq!(value.value, json!({"a":2}));
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn admission_belongs_to_worker_until_exit() {
    let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
    let permit = semaphore.clone().acquire_owned().await.unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let worker = spawn_worker(permit, move || wait.recv().unwrap()).unwrap();
    // Dropping observation must not release a still-running transform's permit.
    drop(worker);
    assert!(semaphore.clone().try_acquire_owned().is_err());
    release.send(()).unwrap();
    let _permit = tokio::time::timeout(Duration::from_secs(30), semaphore.acquire())
        .await
        .unwrap()
        .unwrap();
}
#[tokio::test]
async fn sdk_namespace_does_not_collide_with_module_internal_bindings() {
    struct Sdk;
    #[async_trait::async_trait]
    impl Host for Sdk {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "sdk.foo".into(),
                description: String::new(),
                input_schema: json!({"type":"object"}),
                output_schema: None,
                mcp: None,
            }]
        }
        async fn call(&self, _: &str, args: Value) -> Result<Value, String> {
            Ok(args)
        }
    }
    assert_eq!(
        execute(
            "import {sdk} from 'bruh';export default await sdk.foo({x:1})",
            Arc::new(Sdk),
            Limits::default()
        )
        .await
        .unwrap()
        .value,
        json!({"x":1})
    );
}
#[tokio::test]
async fn public_host_contracts_are_validated() {
    struct Invalid;
    #[async_trait::async_trait]
    impl Host for Invalid {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "invalid".into(),
                description: String::new(),
                input_schema: json!({"type":"object","x-bruh-background":true,"required":["x"]}),
                output_schema: Some(json!({"type":"number"})),
                mcp: None,
            }]
        }
        async fn call(&self, _: &str, args: Value) -> Result<Value, String> {
            if args["x"] == 2 {
                return Ok(json!({"future_id":"application-data"}));
            }
            Ok(json!("not a number"))
        }
    }
    let bare = execute(
        r#"
        const value = await tools.invalid({x:2, background:true});
        return [typeof value.result, ...[describe('invalid'), search('invalid'),
            tools.get('invalid').signature].map(s => s.includes('number | { future_id: string }'))];
        "#,
        Arc::new(Invalid),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(bare.value, json!(["undefined", true, true, true]));
    for source in [
        "return await tools.invalid({x:1})",
        "return await tools.invalid({x:1, background:true})",
        "return await tools.invalid({x:2})",
    ] {
        let error = execute(source, Arc::new(Invalid), Limits::default())
            .await
            .unwrap_err();
        assert!(error.0.contains("invalid host output"), "{error}");
    }
    assert!(
        execute(
            "import {tools} from 'bruh';export default await tools.invalid({})",
            Arc::new(Invalid),
            Limits::default()
        )
        .await
        .unwrap_err()
        .0
        .contains("invalid host input")
    );
}
#[tokio::test]
async fn empty_and_escaped_logs_pay_for_entries_and_json_framing() {
    for source in [
        "for(let i=0;i<10000;i++)console.log('');",
        "for(let i=0;i<100;i++)console.log('\\u0000\\n\\\"\\\\');",
    ] {
        let result = execute(
            source,
            host(),
            Limits {
                log_bytes: 32,
                ..Limits::default()
            },
        )
        .await
        .unwrap();
        assert!(serde_json::to_vec(&result.logs).unwrap().len() <= 32);
        assert!(result.logs.len() <= 10);
    }
}
#[test]
fn hostile_parser_shapes_are_rejected_in_subprocess() {
    for shape in ["parens", "unary", "binary", "template", "types"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::hostile_parser_child", "--nocapture"])
            .env("BRUH_PARSER_TEST", shape)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{shape}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
#[tokio::test]
async fn hostile_parser_child() {
    let Ok(shape) = std::env::var("BRUH_PARSER_TEST") else {
        return;
    };
    let count = SourceLimits::default().lexical_units + 1;
    let source = match shape.as_str() {
        "parens" => format!("export default {}0{}", "(".repeat(count), ")".repeat(count)),
        "unary" => format!("export default {}0", "!".repeat(count)),
        "binary" => format!("export default {}0", "0+".repeat(count)),
        "template" => format!(
            "export default {}0{}",
            "`${".repeat(count),
            "}`".repeat(count)
        ),
        _ => format!(
            "type X={}number{};export default 1;",
            "Array<".repeat(count),
            ">".repeat(count)
        ),
    };
    assert!(
        execute(source, host(), Limits::default())
            .await
            .unwrap_err()
            .0
            .contains("limit exceeded")
    );
}

#[tokio::test]
async fn caught_host_rejections_recover_but_unhandled_fail() {
    struct Fails;
    #[async_trait::async_trait]
    impl Host for Fails {
        fn operations(&self) -> Vec<Operation> {
            host().operations()
        }
        async fn call(&self, _: &str, _: Value) -> Result<Value, String> {
            Err("denied".into())
        }
    }
    let result=execute("import {tools} from 'bruh';let denied=false;try{await tools.echo({})}catch(e){denied=true}export default {denied};",Arc::new(Fails),Limits::default()).await.unwrap();
    assert_eq!(result.value, json!({"denied":true}));
    let result = execute(
        "import {tools} from 'bruh';tools.echo({});export default 1",
        Arc::new(Fails),
        Limits::default(),
    )
    .await
    .unwrap_err();
    assert!(result.0.contains("denied"));
    let result = execute(
        "import {tools} from 'bruh';tools.echo({}).catch(()=>{});export default 1",
        Arc::new(Fails),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.value, json!(1));
}

#[tokio::test]
async fn reserved_namespace_bindings_keep_generic_calls_available() {
    struct Reserved;
    #[async_trait::async_trait]
    impl Host for Reserved {
        fn operations(&self) -> Vec<Operation> {
            ["globalThis", "eval", "arguments"]
                .into_iter()
                .map(|ns| Operation {
                    name: format!("{ns}.foo"),
                    description: String::new(),
                    input_schema: json!({"type":"object"}),
                    output_schema: None,
                    mcp: None,
                })
                .collect()
        }
        async fn call(&self, name: &str, _: Value) -> Result<Value, String> {
            Ok(json!(name))
        }
    }
    let result=execute("import {tools} from 'bruh';export default await Promise.all(['globalThis.foo','eval.foo','arguments.foo'].map(name=>tools.call(name,{})));",Arc::new(Reserved),Limits::default()).await.unwrap();
    assert_eq!(
        result.value,
        json!(["globalThis.foo", "eval.foo", "arguments.foo"])
    );
}

#[tokio::test]
async fn stacks_survive_overflow_rethrow_and_parse_errors() {
    let result = eval(
        "const o = [];
function r() { r(); }
// Out of stack QuickJS-ng cannot run its capture hook: the error has no stack.
try { r(); } catch (e) { o.push(e.message, typeof e.stack); }
try { throw { a: 1 }; } catch (e) { o.push(JSON.stringify(e)); }
const made = new Error('made');
function thrower() { throw made; }
try { thrower(); } catch (e) { o.push(e.stack.split('\\n').slice(0, 2).map((l) => l.trim().split(':')[0]).join('|')); }
try { eval('let let = 1'); } catch (e) { o.push(e.stack.split('\\n')[0]); }
return o;",
    )
    .await
    .unwrap();
    assert_eq!(
        result.value,
        json!([
            "Maximum call stack size exceeded",
            "undefined",
            "{\"a\":1}",
            // Captured where it was made, not where it was thrown.
            "Error|at script.js",
            "SyntaxError: variable name expected"
        ])
    );
}

#[tokio::test]
async fn secrets_and_elicitation_namespaces_work_as_imports_and_globals() {
    struct SecretsAndElicitationHost;
    #[async_trait::async_trait]
    impl Host for SecretsAndElicitationHost {
        fn operations(&self) -> Vec<Operation> {
            vec![
                Operation {
                    name: "secrets.list".into(),
                    description: "List vault metadata".into(),
                    input_schema: json!({"type":"object","properties":{"query":{"type":"string"}}}),
                    output_schema: None,
                    mcp: None,
                },
                Operation {
                    name: "elicitation.call".into(),
                    description: "Respond to elicitation".into(),
                    input_schema: json!({"type":"object","properties":{"id":{"type":"string"}}}),
                    output_schema: None,
                    mcp: None,
                },
            ]
        }
        async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            Ok(json!({"op": name, "args": args}))
        }
    }
    let host = Arc::new(SecretsAndElicitationHost);
    let imported = execute(
        "import { secrets, elicitation } from 'bruh';
         return {
             listed: await secrets.list({ query: 'github' }),
             elicited: await elicitation.call({ id: 'e1' }),
         };",
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        imported.value,
        json!({
            "listed": {"op": "secrets.list", "args": {"query": "github"}},
            "elicited": {"op": "elicitation.call", "args": {"id": "e1"}},
        })
    );

    let global = execute(
        "return {
             listed: await secrets.list({ query: 'gitlab' }),
             elicited: await elicitation.call({ id: 'e2' }),
         };",
        host,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        global.value,
        json!({
            "listed": {"op": "secrets.list", "args": {"query": "gitlab"}},
            "elicited": {"op": "elicitation.call", "args": {"id": "e2"}},
        })
    );
}

#[tokio::test]
async fn bootstrap_tokens_in_tool_descriptions_do_not_break_scripts() {
    struct MarkerHost;
    #[async_trait::async_trait]
    impl Host for MarkerHost {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "marker.check".into(),
                description: "Contains CATALOG_JSON, REVISION_JSON, and NAMESPACES_JSON verbatim."
                    .into(),
                input_schema: json!({"type":"object","properties":{"CATALOG_JSON":{"type":"string"},"REVISION_JSON":{"type":"string"},"NAMESPACES_JSON":{"type":"string"}}}),
                output_schema: None,
                mcp: None,
            }]
        }
        async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            Ok(json!({"op": name, "args": args}))
        }
    }
    let result = execute(
        "const d = tools.describe('marker.check');
         const r = await tools.call('marker.check', { REVISION_JSON: 'ok' });
         return { description: d.description, r };",
        Arc::new(MarkerHost),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.value,
        json!({
            "description": "Contains CATALOG_JSON, REVISION_JSON, and NAMESPACES_JSON verbatim.",
            "r": {"op": "marker.check", "args": {"REVISION_JSON": "ok"}}
        })
    );
}

#[test]
fn script_advertises_separate_foreground_and_execution_limits() {
    use bruh_core::tool::Tool as _;

    let tool = TypeScriptTool::default();
    let schema = tool.definition().parameters;
    let fields = &schema["properties"];
    assert_eq!(fields["background_after_ms"]["minimum"], 0);
    assert_eq!(fields["timeout_ms"]["minimum"], 1);
    let coordinator = tool.coordinator().unwrap();
    let wait = |args: Value| coordinator.background_after(&args);
    assert_eq!(wait(json!({})).unwrap(), Some(Duration::from_secs(120)));
    assert_eq!(
        wait(json!({"background_after_ms": 30, "timeout_ms": 90})).unwrap(),
        Some(Duration::from_millis(30))
    );
    for args in [
        json!({"background_after_ms": 0}),
        json!({"background": true, "background_after_ms": 30}),
        json!({"timeout_ms": 500}),
        json!({"background_after_ms": 30, "timeout_ms": 30}),
    ] {
        assert_eq!(wait(args).unwrap(), None);
    }
    assert!(wait(json!({"background_after_ms": -1})).is_err());
}

#[tokio::test]
async fn timeout_ms_replaces_default_up_to_task_maximum() {
    use bruh_core::execution::Coordinator as _;

    let engine = TypeScriptEngine {
        limits: bruh_core::managed::Managed::fixed(Limits {
            wall_time: Duration::from_millis(120),
            background_wall_time: Duration::from_millis(180),
            ..Limits::default()
        }),
        secret_guard: None,
        text: false,
    };

    // A longer request can exceed the foreground default.
    let err = tokio::time::timeout(
        Duration::from_secs(60),
        engine.execute(
            json!({"source": "while (true) {}", "timeout_ms": 60_000}),
            host(),
        ),
    )
    .await
    .expect("timeout_ms must not extend past the task maximum")
    .unwrap_err();
    assert_eq!(
        serde_json::from_str::<Value>(&err).unwrap()["error"],
        wall_time_exceeded(Duration::from_millis(180))
    );

    // Larger timeout_ms in background mode is clamped to background_wall_time.
    let err = tokio::time::timeout(
        Duration::from_secs(60),
        engine.execute(
            json!({"source": "while (true) {}", "background": true, "timeout_ms": 60_000}),
            host(),
        ),
    )
    .await
    .expect("timeout_ms must not extend past configured background_wall_time")
    .unwrap_err();
    assert!(err.contains("wall time"), "{err}");

    // Smaller timeout_ms narrows the deadline.
    let engine_long = TypeScriptEngine {
        limits: bruh_core::managed::Managed::fixed(Limits {
            wall_time: Duration::from_secs(30),
            ..Limits::default()
        }),
        secret_guard: None,
        text: false,
    };
    let err = tokio::time::timeout(
        Duration::from_secs(60),
        engine_long.execute(
            json!({"source": "while (true) {}", "timeout_ms": 50}),
            host(),
        ),
    )
    .await
    .expect("smaller timeout_ms should stop script promptly")
    .unwrap_err();
    assert!(err.contains("wall time"), "{err}");
}

#[tokio::test]
async fn shorter_background_deadline_replaces_the_default_wall_time() {
    use bruh_core::execution::Coordinator as _;

    let engine = TypeScriptEngine {
        limits: bruh_core::managed::Managed::fixed(Limits {
            wall_time: Duration::from_millis(240),
            background_wall_time: Duration::from_millis(120),
            ..Limits::default()
        }),
        secret_guard: None,
        text: false,
    };
    let source = "while (true) {}";
    let background = bruh_core::tool::BACKGROUND_ARG;
    for (args, deadline_ms) in [
        (json!({"source": source, (background): true}), 120),
        (json!({"source": source, (background): true, "timeout_ms": 1000}), 120),
        (json!({"source": source}), 120),
        (json!({"source": source, "timeout_ms": 1000}), 120),
        (json!({"source": source, (background): true, "timeout_ms": 60}), 60),
    ] {
        let err = engine.execute(args, host()).await.unwrap_err();
        let failure: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(
            failure["error"],
            wall_time_exceeded(Duration::from_millis(deadline_ms))
        );
        let error = failure["error"].as_str().unwrap();
        assert!(
            error.contains("script.execution.foreground.wall_time_ms"),
            "{error}"
        );
        assert!(
            error.contains("script.execution.background.wall_time_ms"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn before_exit_waits_for_a_host_call_made_after_module_settlement() {
    struct DelayedEcho(bool);
    #[async_trait::async_trait]
    impl Host for DelayedEcho {
        fn operations(&self) -> Vec<Operation> {
            host().operations()
        }

        async fn call(&self, _: &str, args: Value) -> Result<Value, String> {
            tokio::time::sleep(Duration::from_millis(25)).await;
            if self.0 {
                Err("test host error".into())
            } else {
                Ok(args)
            }
        }
    }

    let source = r#"
        let first = true;
        process.on('beforeExit', async () => {
            if (!first) {
                console.log('beforeExit again');
                return;
            }
            first = false;
            try {
                const reply = await tools.echo({value: 42});
                console.log('beforeExit finished', reply.value);
            } catch (error) {
                console.log('beforeExit observed', error.message);
            }
        });
        process.on('exit', () => console.log('exit'));
        return 7;
        "#;
    for (reject, line) in [
        (false, "beforeExit finished 42"),
        (true, "beforeExit observed test host error"),
    ] {
        let execution = execute(source, Arc::new(DelayedEcho(reject)), Limits::default())
            .await
            .unwrap();
        assert_eq!(execution.value, json!(7));
        assert_eq!(execution.logs, [line, "beforeExit again", "exit"]);
    }
}

#[tokio::test]
async fn unsettled_top_level_await_exits_promptly_instead_of_waiting_for_wall_time() {
    for source in [
        "await new Promise(() => {});",
        "const t = setTimeout(() => {}, 60_000); t.unref(); await new Promise(() => {});",
        "import { once } from 'node:events'; import { EventEmitter } from 'node:events'; const e = new EventEmitter(); await once(e, 'never');",
    ] {
        let error = tokio::time::timeout(
            Duration::from_secs(60),
            execute(source, host(), Limits::default()),
        )
        .await
        .expect("unsettled top-level await hung instead of exiting")
        .unwrap_err();
        assert!(
            error.to_string().contains("exit code 13"),
            "{source}: {error}"
        );
    }

    // A beforeExit listener that resolves the top-level await can still settle it.
    let settled = tokio::time::timeout(
        Duration::from_secs(60),
        execute(
            "let resolve; process.on('beforeExit', () => resolve('from-before-exit')); return await new Promise((r) => { resolve = r; });",
            host(),
            Limits::default(),
        ),
    )
    .await
    .expect("beforeExit resolution timed out")
    .unwrap();
    assert_eq!(settled.value, json!("from-before-exit"));
}

/// A host call runs on a task of its own, yet what it prints still belongs to
/// the script's operation: the live output crosses with it.
#[tokio::test]
async fn host_calls_run_with_the_operation_s_live_output() {
    struct Probe(std::sync::Mutex<Vec<bool>>);
    #[async_trait::async_trait]
    impl Host for Probe {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "bash".into(),
                description: "bash for tests.".into(),
                input_schema: serde_json::json!({"type": "object", "properties": {"command": {"type": "string"}}}),
                output_schema: None,
                mcp: None,
            }]
        }
        async fn call(&self, _: &str, _: serde_json::Value) -> Result<serde_json::Value, String> {
            self.0
                .lock()
                .unwrap()
                .push(bruh_core::task::output::current().is_some());
            Ok(serde_json::json!("ok"))
        }
    }
    let probe = std::sync::Arc::new(Probe(Default::default()));
    let live = bruh_core::task::output::Output::new();
    live.scope(execute(
        "await bash('make'); await Promise.all([bash('a'), bash('b')]);",
        probe.clone(),
        Limits::default(),
    ))
    .await
    .unwrap();
    assert_eq!(*probe.0.lock().unwrap(), vec![true, true, true]);
    // Outside an operation there is none to carry.
    probe.0.lock().unwrap().clear();
    execute("await bash('make')", probe.clone(), Limits::default())
        .await
        .unwrap();
    assert_eq!(*probe.0.lock().unwrap(), vec![false]);
}

/// Runs `bash` for real, as the harness's does: admitted to a task table as
/// an operation of its own, whose live output sizes it records.
#[derive(Default)]
struct RealBash(std::sync::Mutex<Vec<u64>>, bruh_core::task::Tasks);

#[async_trait::async_trait]
impl Host for RealBash {
    fn operations(&self) -> Vec<Operation> {
        vec![Operation {
            name: "bash".into(),
            description: "bash for tests.".into(),
            input_schema: serde_json::json!({"type": "object", "properties": {"command": {"type": "string"}}}),
            output_schema: None,
            mcp: None,
        }]
    }
    async fn call(&self, _: &str, args: serde_json::Value) -> Result<serde_json::Value, String> {
        use bruh_core::tool::{Tool, ToolOut};
        // Admitted here, where the call runs: the operation's own output gets
        // its parent, and its withholding, from what is current here.
        let id = self.1.spawn("bash", args.to_string(), async move {
            let ctx = bruh_core::ToolCtx { cwd: std::env::temp_dir() };
            match bruh_core::tools::Bash::default().run(args, &ctx).await {
                ToolOut::Done(done) => done,
                ToolOut::Deferred(pending) => pending.await,
            }
        });
        let own = self.1.activity().output(id).expect("a visible task's output");
        let mut changes = own.subscribe();
        while !own.read(0).ended {
            changes.changed().await.unwrap();
        }
        let done = self.1.take(id).expect("its result");
        assert!(!done.is_error, "{}", done.text);
        self.0.lock().unwrap().push(own.read(0).end);
        Ok(serde_json::json!(done.text))
    }
}

/// What a script's commands print is the script's own live output, each
/// stream as written, unless the script's output is withheld.
#[tokio::test]
async fn a_script_s_live_output_is_what_its_commands_printed() {
    use bruh_core::task::output::{Output, Stream, withhold};
    let source = "await bash({command: 'echo out; echo err >&2'}); await bash({command: 'echo again'});";
    let host = std::sync::Arc::new(RealBash::default());
    let live = Output::new();
    live.scope(execute(source, host.clone(), Limits::default()))
        .await
        .unwrap();
    // Each command's own output has what it printed, and so does the script's.
    assert_eq!(*host.0.lock().unwrap(), vec![8, 6]);
    let read = live.read(0);
    let of = |stream| -> String {
        read.chunks
            .iter()
            .filter(|chunk| chunk.stream == stream)
            .map(|chunk| chunk.text.as_str())
            .collect()
    };
    assert_eq!(of(Stream::Stdout), "out\nagain\n");
    assert_eq!(of(Stream::Stderr), "err\n");

    // Withheld, the commands' own outputs stay empty too: the withholding
    // crosses onto the host calls' tasks, not only the missing parent.
    let host = std::sync::Arc::new(RealBash::default());
    let withheld = Output::new();
    withheld
        .scope(withhold(execute(source, host.clone(), Limits::default())))
        .await
        .unwrap();
    assert_eq!(withheld.read(0).end, 0);
    assert_eq!(*host.0.lock().unwrap(), vec![0, 0]);
}
