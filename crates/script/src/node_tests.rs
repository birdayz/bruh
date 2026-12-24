//! Node's child_process and util.promisify against real local processes.
use super::*;
use bruh_core::{fs_op, process_run};
use serde_json::json;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;

/// Runs every request locally in `cwd`, as an admitted bash call would, or
/// refuses it like a gate.
struct Processes {
    cwd: tempfile::TempDir,
    refuse: bool,
    scratchpad: Option<PathBuf>,
    calls: Mutex<Vec<(String, String)>>,
    files: fs_op::Files,
    open_files: Mutex<HashSet<u64>>,
    dup_budget: Mutex<Option<(usize, fs_op::Error)>>,
}
#[async_trait::async_trait]
impl Host for Processes {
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
        Ok(args)
    }
    async fn process(
        &self,
        api: &str,
        request: process_run::Request,
    ) -> Result<process_run::Output, String> {
        self.calls
            .lock()
            .unwrap()
            .push((api.to_owned(), request.command_line()));
        if self.refuse {
            return Err("tool call blocked: classifier judged the call risky".into());
        }
        Ok(bruh_core::process::Journal::new(None)
            .with_scratchpad(self.scratchpad.as_deref())
            .enter(process_run::run(request, self.cwd.path(), None))
            .await)
    }
    async fn spawn(
        &self,
        api: &str,
        request: process_run::Request,
        pipes: process_run::Pipes,
    ) -> Result<Result<process_run::Spawned, i32>, String> {
        self.calls
            .lock()
            .unwrap()
            .push((api.to_owned(), request.command_line()));
        if self.refuse {
            return Err("tool call blocked: classifier judged the call risky".into());
        }
        Ok(bruh_core::process::Journal::new(None)
            .with_scratchpad(self.scratchpad.as_deref())
            .enter(async { process_run::spawn(&request, pipes, self.cwd.path(), None) })
            .await)
    }
    async fn fs(&self, request: fs_op::Request) -> Result<fs_op::Response, fs_op::Error> {
        if matches!(request, fs_op::Request::Dup { .. }) {
            let mut budget = self.dup_budget.lock().unwrap();
            if let Some((remaining, error)) = budget.as_mut() {
                if *remaining == 0 {
                    return Err(error.clone());
                }
                *remaining -= 1;
            }
        }
        let closed = match request {
            fs_op::Request::Close { fd } => Some(fd),
            _ => None,
        };
        let result = fs_op::run_local(request, self.cwd.path(), &self.files);
        if let Ok(response) = &result {
            let mut open = self.open_files.lock().unwrap();
            if let fs_op::Response::Fd(fd) = response {
                open.insert(*fd);
            }
            if let Some(fd) = closed {
                assert!(open.remove(&fd), "closed an untracked file handle {fd}");
            }
        }
        result
    }
    fn cwd(&self) -> Option<PathBuf> {
        Some(self.cwd.path().to_owned())
    }
    fn scratchpad(&self) -> Option<PathBuf> {
        self.scratchpad.clone()
    }
}
fn processes(refuse: bool) -> Arc<Processes> {
    Arc::new(Processes {
        cwd: tempfile::tempdir().unwrap(),
        refuse,
        scratchpad: None,
        calls: Mutex::new(Vec::new()),
        files: fs_op::Files::default(),
        open_files: Mutex::new(HashSet::new()),
        dup_budget: Mutex::new(None),
    })
}
async fn run(source: &str, host: Arc<Processes>) -> Value {
    match execute(source, host, Limits::default()).await {
        Ok(execution) => execution.value,
        Err(error) => panic!("{error}"),
    }
}
async fn node(source: &str) -> Value {
    run(source, processes(false)).await
}

#[tokio::test]
async fn scratchpad_is_captured_for_guest_and_child_environments() {
    let mut host = processes(false);
    let scratchpad = host.cwd.path().join("session-scratch");
    Arc::get_mut(&mut host).unwrap().scratchpad = Some(scratchpad.clone());
    // The interpreter runs on another thread; its descriptor, not task-local
    // state or an ambient environment variable, must seed process.env.
    let result = run(
        r#"
        import { execFileSync, execFile, spawnSync } from 'node:child_process';
        import { promisify } from 'node:util';
        const inherited = execFileSync('/usr/bin/env', { encoding: 'utf8' });
        const asynchronous = await promisify(execFile)('/usr/bin/env');
        const empty = spawnSync('/usr/bin/env', { env: {}, encoding: 'utf8' });
        return { scratch: process.env.BRUH_SCRATCH, inherited,
                 asynchronous: asynchronous.stdout, empty: empty.stdout };
    "#,
        host,
    )
    .await;
    assert_eq!(result["scratch"], scratchpad.to_string_lossy().as_ref());
    let expected = format!("BRUH_SCRATCH={}\n", scratchpad.display());
    assert!(result["inherited"].as_str().unwrap().contains(&expected));
    assert!(result["asynchronous"].as_str().unwrap().contains(&expected));
    assert_eq!(result["empty"], "");
}

#[test]
fn unavailable_scratchpad_removes_stale_ambient_environment() {
    const MARKER: &str = "BRUH_TEST_STALE_SCRATCH";
    if std::env::var_os(MARKER).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "node_tests::unavailable_scratchpad_removes_stale_ambient_environment",
                "--nocapture",
            ])
            .env(MARKER, "1")
            .env(bruh_core::process::SCRATCH_ENV, "/stale/session/scratch")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let result = node(
            r#"
            import { execFileSync } from 'node:child_process';
            return [process.env.BRUH_SCRATCH ?? null,
                    execFileSync('/usr/bin/env', { encoding: 'utf8' })];
        "#,
        )
        .await;
        assert_eq!(result[0], Value::Null);
        assert!(!result[1].as_str().unwrap().contains("BRUH_SCRATCH="));
    });
}

/// The natives a process binding drives: a synchronous spawn, asynchronous
/// stdin writes and close, events until the exit, and a referenced handle
/// keeping the script alive until then.
#[tokio::test]
async fn a_running_child_keeps_the_script_alive_and_reports_in_order() {
    let host = processes(false);
    let execution = execute(
        r#"
        const env = globalThis.__realm.env;
        const { natives } = env;
        const [ok, meta] = natives.childSync(JSON.stringify({
            op: 'spawn', api: 'child_process.spawn', file: '/bin/sh',
            // Exits only once its stdin is ended: an end request racing the
            // exit would be refused, as a write to an exited child is.
            args: ['-c', 'read line; echo "got $line"; echo oops >&2; cat >/dev/null; exit 3'],
            cwd: null, env: null, stdio: ['pipe', 'pipe', 'pipe'],
        }));
        const { handle, pid } = JSON.parse(meta);
        const seen = { stdout: '', stderr: '', exit: null, writes: [] };
        env.loop.handle[3] += 1;
        env.handles.set(handle, (kind, meta, bytes) => {
          if (kind === 'exit') { seen.exit = meta; env.loop.handle[3] -= 1; env.handles.delete(handle); }
          else seen[kind] += String.fromCharCode(...new Uint8Array(bytes));
        });
        const request = (op, data) => {
          const id = natives.child(JSON.stringify({ op, handle }), data);
          env.pending.set(id, (ok) => seen.writes.push([op, ok]));
        };
        request('write', new Uint8Array([104, 105, 10]));
        request('end');
        const [killed, refusal] = natives.childSync(JSON.stringify({ op: 'kill', handle: 999999, signal: 15 }));
        process.on('exit', () => console.log(JSON.stringify({ ok, pid: typeof pid, seen, killed, refusal: JSON.parse(refusal) })));
        "#,
        host.clone(),
        Limits {
            wall_time: Duration::from_secs(60),
            ..Limits::default()
        },
    )
    .await
    .unwrap();
    let reported: Value =
        serde_json::from_str(execution.logs.last().expect("the exit report")).unwrap();
    assert_eq!(
        reported,
        json!({
            "ok": true, "pid": "number", "killed": false, "refusal": {"errno": -libc::ESRCH},
            "seen": {
                "stdout": "got hi\n", "stderr": "oops\n",
                "exit": {"status": 3, "signal": null},
                "writes": [["write", true], ["end", true]],
            },
        })
    );
    assert_eq!(host.calls.lock().unwrap()[0].0, "child_process.spawn");
}

#[tokio::test]
async fn a_refused_spawn_starts_nothing() {
    let host = processes(true);
    let value = run(
        r#"
        const [ok, meta] = globalThis.__realm.env.natives.childSync(JSON.stringify({
            op: 'spawn', api: 'child_process.spawn', file: 'touch', args: ['spawned'],
            cwd: null, env: null, stdio: ['ignore', 'ignore', 'ignore'],
        }));
        return [ok, JSON.parse(meta)];
        "#,
        host.clone(),
    )
    .await;
    assert_eq!(
        value,
        json!([false, {"denied": "tool call blocked: classifier judged the call risky"}])
    );
    assert!(!host.cwd.path().join("spawned").exists());
}

/// Gone, or a zombie nothing will run again. Waits asynchronously: aborted
/// host tasks are dropped by this test's runtime.
async fn gone(pid: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()));
        match stat {
            Err(_) => return true,
            Ok(stat)
                if stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, s)| s.starts_with('Z')) =>
            {
                return true;
            }
            Ok(_) if Instant::now() > deadline => return false,
            Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

#[tokio::test]
async fn exec_callback_results_and_nodes_failure_shape() {
    let value = node(r#"
        import { exec } from 'node:child_process';
        const result = (command: string, options?: object) => new Promise(resolve =>
            exec(command, options ?? {}, (error, stdout, stderr) => resolve({ error, stdout, stderr })));
        const ok: any = await result('printf out; printf err >&2');
        const failed: any = await result('printf out; printf err >&2; exit 3');
        const e = failed.error;
        export default {
            ok: [ok.error, ok.stdout, ok.stderr],
            failed: {
                isError: e instanceof Error, message: e.message, keys: Object.keys(e),
                code: e.code, killed: e.killed, signal: e.signal, cmd: e.cmd,
                stdout: failed.stdout, stderr: failed.stderr,
                // The callback form carries streams as arguments, not properties.
                hasStdout: 'stdout' in e,
            },
        };
    "#).await;
    assert_eq!(value["ok"], json!([null, "out", "err"]));
    assert_eq!(
        value["failed"],
        json!({
            "isError": true,
            "message": "Command failed: printf out; printf err >&2; exit 3\nerr",
            "keys": ["code", "killed", "signal", "cmd"],
            "code": 3, "killed": false, "signal": null,
            "cmd": "printf out; printf err >&2; exit 3",
            "stdout": "out", "stderr": "err", "hasStdout": false,
        })
    );
}

#[tokio::test]
async fn promisified_exec_and_exec_file_resolve_streams_and_reject_with_them() {
    let host = processes(false);
    let value = run(
        r#"
        import { exec, execFile, execFileSync } from 'node:child_process';
        import { promisify } from 'node:util';
        import type { ExecException } from 'node:child_process';
        const run = promisify(execFile);
        const sh = promisify(exec);
        execFileSync('git', ['init', '-q']);
        const { stdout } = await run('git', ['status', '--short']);
        const echoed = await run('printf', ['%s|%s', 'a b', "it's"]);
        const pending = sh('printf partial; exit 2');
        const child = pending.child;
        let rejected: any;
        try { await pending; } catch (error) { rejected = error as ExecException; }
        export default {
            stdout, echoed: echoed.stdout, stderr: echoed.stderr,
            custom: promisify(exec) === (exec as any)[promisify.custom],
            symbol: promisify.custom === Symbol.for('nodejs.util.promisify.custom'),
            keys: Object.keys(rejected), code: rejected.code, out: rejected.stdout,
            pid: typeof child.pid, exitCode: child.exitCode,
        };
    "#,
        host.clone(),
    )
    .await;
    assert_eq!(
        value,
        json!({
            "stdout": "", "echoed": "a b|it's", "stderr": "",
            "custom": true, "symbol": true,
            "keys": ["code", "killed", "signal", "cmd", "stdout", "stderr"],
            "code": 2, "out": "partial", "pid": "number", "exitCode": 2,
        })
    );
    let calls = host.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|(api, _)| api.as_str())
            .collect::<Vec<_>>(),
        [
            "child_process.execFileSync",
            "child_process.execFile",
            "child_process.execFile",
            "child_process.exec"
        ]
    );
    assert_eq!(calls[2].1, "printf '%s|%s' 'a b' 'it'\\''s'");
    assert_eq!(calls[3].1, "printf partial; exit 2");
}

#[tokio::test]
async fn sync_forms_return_buffers_or_strings_and_throw_nodes_shape() {
    let value = node(r#"
        import { execSync, execFileSync } from 'child_process';
        const raw = execSync('printf héllo');
        let failure: any;
        try { execSync('printf out; printf err >&2; exit 3'); } catch (error) { failure = error; }
        let missing: any;
        try { execFileSync('bruh-no-such-program', ['x']); } catch (error) { missing = error; }
        export default {
            global: typeof Buffer,
            text: raw.toString(), length: raw.length, first: raw[0],
            slice: raw.toString('utf8', 1, 3), hex: raw.toString('hex'), base64: raw.toString('base64'),
            uint8: raw instanceof Uint8Array, json: JSON.stringify(execSync('printf ab')),
            utf8: execSync('printf ok', { encoding: 'utf8' }),
            input: execSync('cat', { input: 'from stdin' }).toString(),
            bytes: execFileSync('cat', { input: new Uint8Array([104, 105]), encoding: 'latin1' }),
            failure: {
                message: failure.message, keys: Object.keys(failure), status: failure.status,
                signal: failure.signal, stdout: failure.stdout.toString(), stderr: failure.stderr.toString(),
                output: failure.output.map((o: any) => o && o.toString()), pid: typeof failure.pid,
            },
            missing: {
                message: missing.message, code: missing.code, errno: missing.errno < 0,
                syscall: missing.syscall, path: missing.path, spawnargs: missing.spawnargs,
                status: missing.status, stdout: missing.stdout, self: missing.error === missing,
            },
            unknownEncoding: (() => { try { raw.toString('nope'); } catch (e: any) { return e.code; } })(),
        };
    "#).await;
    assert_eq!(
        value,
        json!({
            "global": "function",
            "text": "héllo", "length": 6, "first": 104, "slice": "é",
            "hex": "68c3a96c6c6f", "base64": "aMOpbGxv", "uint8": true,
            "json": "{\"type\":\"Buffer\",\"data\":[97,98]}",
            "utf8": "ok", "input": "from stdin", "bytes": "hi",
            "failure": {
                "message": "Command failed: printf out; printf err >&2; exit 3\nerr",
                "keys": ["status", "signal", "output", "pid", "stdout", "stderr"],
                "status": 3, "signal": null, "stdout": "out", "stderr": "err",
                "output": [null, "out", "err"], "pid": "number",
            },
            "missing": {
                "message": "spawnSync bruh-no-such-program ENOENT", "code": "ENOENT", "errno": true,
                "syscall": "spawnSync bruh-no-such-program", "path": "bruh-no-such-program",
                // Node leaves stdout undefined when nothing started.
                "spawnargs": ["x"], "status": null, "self": true,
            },
            "unknownEncoding": "ERR_UNKNOWN_ENCODING",
        })
    );
}

#[tokio::test]
async fn env_replaces_cwd_resolves_and_encodings_select_buffers() {
    let host = processes(false);
    std::fs::create_dir(host.cwd.path().join("sub")).unwrap();
    let value = run(r#"
        import { exec, execFile } from 'node:child_process';
        import { promisify } from 'node:util';
        const sh = promisify(exec), file = promisify(execFile);
        const env = await sh('printf "%s|%s" "$ONLY" "$HOME"', { env: { ONLY: 1, SKIP: undefined } });
        const pwd = await file('pwd', { cwd: 'sub' });
        const buffer = await sh('printf ab', { encoding: 'buffer' });
        const hex = await sh('printf ab', { encoding: 'hex' });
        const nullEncoding = await sh('printf ab', { encoding: null });
        export default {
            env: env.stdout, pwd: pwd.stdout.trim().endsWith('/sub'),
            buffer: [buffer.stdout instanceof Uint8Array, buffer.stdout.toString(), buffer.stderr.length],
            hex: hex.stdout, nullEncoding: nullEncoding.stdout instanceof Uint8Array,
        };
    "#, host.clone()).await;
    assert_eq!(
        value,
        json!({"env":"1|","pwd":true,"buffer":[true,"ab",0],"hex":"6162","nullEncoding":true})
    );
    let calls = host.calls.lock().unwrap();
    assert_eq!(
        calls[0].1,
        "env -i ONLY=1 /bin/sh -c 'printf \"%s|%s\" \"$ONLY\" \"$HOME\"'"
    );
    assert_eq!(calls[1].1, "cd sub && pwd");
}

#[tokio::test]
async fn max_buffer_overflow_kills_and_reports_nodes_error() {
    let host = processes(false);
    let value = run(r#"
        import { exec, execSync } from 'node:child_process';
        const result: any = await new Promise(resolve =>
            exec('sleep 30 & echo $! > pid; yes x', { maxBuffer: 100 }, (error, stdout) => resolve({ error, stdout })));
        let sync: any;
        try { execSync('yes y', { maxBuffer: 10 }); } catch (error) { sync = error; }
        export default {
            range: result.error instanceof RangeError, code: result.error.code,
            message: result.error.message, cmd: result.error.cmd, length: result.stdout.length,
            sync: [sync.code, sync.signal, sync.stdout.length, sync.message],
        };
    "#, host.clone()).await;
    assert_eq!(
        value,
        json!({
            "range": true, "code": "ERR_CHILD_PROCESS_STDIO_MAXBUFFER",
            "message": "stdout maxBuffer length exceeded",
            "cmd": "sleep 30 & echo $! > pid; yes x", "length": 100,
            "sync": ["ENOBUFS", "SIGTERM", 10, "spawnSync /bin/sh ENOBUFS"],
        })
    );
    let pid = std::fs::read_to_string(host.cwd.path().join("pid")).unwrap();
    assert!(
        gone(&pid).await,
        "background group member survived maxBuffer"
    );
}

#[tokio::test]
async fn timeouts_kill_the_group_with_the_kill_signal() {
    let host = processes(false);
    let started = Instant::now();
    let value = run(r#"
        import { exec, execSync } from 'node:child_process';
        const result: any = await new Promise(resolve =>
            exec('sleep 30 & echo $! > pid; sleep 30', { timeout: 100 }, (error, stdout) => resolve({ error, stdout })));
        let sync: any;
        try { execSync('sleep 30', { timeout: 100, killSignal: 'SIGINT' }); } catch (error) { sync = error; }
        const e = result.error;
        export default {
            message: e.message, code: e.code, killed: e.killed, signal: e.signal,
            sync: [sync.code, sync.errno < 0, sync.signal, sync.status, sync.message],
        };
    "#, host.clone()).await;
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(
        value,
        json!({
            "message": "Command failed: sleep 30 & echo $! > pid; sleep 30\n",
            "code": null, "killed": true, "signal": "SIGTERM",
            "sync": ["ETIMEDOUT", true, "SIGINT", null, "spawnSync /bin/sh ETIMEDOUT"],
        })
    );
    let pid = std::fs::read_to_string(host.cwd.path().join("pid")).unwrap();
    assert!(
        gone(&pid).await,
        "background group member survived the timeout"
    );
}

#[tokio::test]
async fn spawn_errors_follow_nodes_errno_shape() {
    let value = node(r#"
        import { execFile } from 'node:child_process';
        const e: any = await new Promise(resolve => execFile('bruh-no-such-program', ['a'], error => resolve(error)));
        export default { message: e.message, errno: e.errno < 0, code: e.code, syscall: e.syscall,
            path: e.path, spawnargs: e.spawnargs, cmd: e.cmd };
    "#).await;
    assert_eq!(
        value,
        json!({
            "message": "spawn bruh-no-such-program ENOENT", "errno": true, "code": "ENOENT",
            "syscall": "spawn bruh-no-such-program", "path": "bruh-no-such-program",
            "spawnargs": ["a"], "cmd": "bruh-no-such-program a",
        })
    );
}

#[tokio::test]
async fn refusal_reaches_the_script_as_access_denied_and_nothing_runs() {
    let host = processes(true);
    let value = run(r#"
        import { exec, execSync } from 'node:child_process';
        const e: any = await new Promise(resolve => exec('touch spawned', error => resolve(error)));
        let sync: any;
        try { execSync('touch spawned'); } catch (error) { sync = error; }
        export default { async: [e.code, e.permission, e.message, e.cmd], sync: [sync.code, sync.message] };
    "#, host.clone()).await;
    assert_eq!(
        value,
        json!({
            "async": ["ERR_ACCESS_DENIED", "ChildProcess", "tool call blocked: classifier judged the call risky", "touch spawned"],
            "sync": ["ERR_ACCESS_DENIED", "tool call blocked: classifier judged the call risky"],
        })
    );
    assert!(!host.cwd.path().join("spawned").exists());
    assert_eq!(host.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn invalid_options_throw_nodes_errors_and_refused_ones_start_nothing() {
    let host = processes(false);
    let value = run(r#"
        import * as cp from 'node:child_process';
        import cpDefault from 'child_process';
        import { exec } from 'node:child_process';
        const thrown = (f: () => unknown) => { try { f(); return null; } catch (e: any) { return [e.name, e.code, e.message]; } };
        export default {
            same: cpDefault.exec === exec && cp.exec === exec,
            // Never a change of credentials, nor a child outliving the script.
            uid: thrown(() => cp.exec('true', { uid: 0 })),
            gid: cp.spawnSync('true', { gid: 0 }).error.code,
            detached: thrown(() => cp.spawn('true', { detached: true })),
            // No IPC channel and no descriptors of the script's own.
            ipc: thrown(() => cp.spawn('true', { stdio: ['pipe', 'pipe', 'pipe', 'ipc'] })),
            fd: thrown(() => cp.spawn('true', { stdio: ['pipe', 5, 'pipe'] })),
            // What Node accepts runs.
            inherit: thrown(() => cp.execSync('true', { stdio: 'inherit' })),
            windowsHide: thrown(() => cp.execFile('true', [], { windowsHide: true })),
            signal: thrown(() => cp.execFileSync('true', { signal: {} as any })),
            command: thrown(() => (cp.exec as any)(42)),
            callback: thrown(() => (cp.execFile as any)('true', [], {}, 'nope')),
            timeout: thrown(() => cp.exec('true', { timeout: -1 })),
            maxBuffer: thrown(() => cp.exec('true', { maxBuffer: 'big' as any })),
            killSignal: thrown(() => cp.exec('true', { killSignal: 'SIGNOPE' as any })),
            nul: thrown(() => cp.exec('true\u0000')),
            input: thrown(() => cp.execSync('cat', { input: 42 as any })),
        };
    "#, host.clone()).await;
    assert_eq!(
        value,
        json!({
            "same": true,
            "uid": ["Error", "EPERM", "spawn EPERM"],
            "gid": "EPERM",
            "detached": ["Error", "EPERM", "spawn EPERM"],
            "ipc": ["Error", "ENOTSUP", "spawn ENOTSUP"],
            "fd": ["Error", "ENOTSUP", "spawn ENOTSUP"],
            "inherit": null, "windowsHide": null, "signal": null,
            "command": ["TypeError", "ERR_INVALID_ARG_TYPE", "The \"command\" argument must be of type string. Received type number (42)"],
            "callback": ["TypeError", "ERR_INVALID_ARG_TYPE", "The \"callback\" argument must be of type function. Received type string ('nope')"],
            "timeout": ["RangeError", "ERR_OUT_OF_RANGE", "The value of \"timeout\" is out of range. It must be >= 0 && <= 9007199254740991. Received -1"],
            "maxBuffer": ["TypeError", "ERR_INVALID_ARG_TYPE", "The \"options.maxBuffer\" property must be of type number. Received type string ('big')"],
            "killSignal": ["TypeError", "ERR_UNKNOWN_SIGNAL", "Unknown signal: SIGNOPE"],
            "nul": ["TypeError", "ERR_INVALID_ARG_VALUE", "The argument 'command' must be a string without null bytes. Received 'true\\x00'"],
            "input": ["TypeError", "ERR_INVALID_ARG_TYPE", "The \"options.stdio[0]\" property must be of type string or an instance of Buffer, TypedArray, or DataView. Received type number (42)"],
        })
    );
    // Only the three accepted calls reached the host.
    assert_eq!(host.calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn every_child_process_export_is_nodes_and_other_imports_fail_before_execution() {
    let value = node(
        "import * as cp from 'node:child_process'; export default Object.keys(cp).filter(k => k !== 'default').sort();",
    )
    .await;
    assert_eq!(
        value,
        json!([
            "ChildProcess",
            "_forkChild",
            "exec",
            "execFile",
            "execFileSync",
            "execSync",
            "fork",
            "spawn",
            "spawnSync"
        ])
    );
    for (source, expected) in [
        (
            "import leftPad from 'left-pad'; leftPad('x');",
            "Only imports from explicit local paths, bruh and Node's built-in modules are supported",
        ),
        (
            "import internals from 'node:internal/util'; internals.x();",
            "Only imports from explicit local paths, bruh and Node's built-in modules are supported",
        ),
    ] {
        let host = processes(false);
        let error = execute(source, host.clone(), Limits::default())
            .await
            .unwrap_err()
            .0;
        assert!(error.contains(expected), "{source}: {error}");
        assert!(host.calls.lock().unwrap().is_empty());
    }
    // Explicit type imports are erased; value imports retain ESM semantics.
    let value = node(
        "import { execSync, type ExecSyncOptions } from 'node:child_process'; const o: ExecSyncOptions = { encoding: 'utf8' }; export default execSync('printf typed', o);",
    )
    .await;
    assert_eq!(value, "typed");
}

#[tokio::test]
async fn generic_promisify_follows_node() {
    let value = node(r#"
        import { promisify } from 'node:util';
        const double = promisify((n: number, cb: (e: any, v?: number) => void) => cb(null, n * 2));
        const fail = promisify((cb: (e: any) => void) => cb(new Error('no')));
        const thrown = promisify(() => { throw new Error('sync'); });
        function custom() {}
        (custom as any)[promisify.custom] = () => 'custom';
        let error = '';
        try { await fail(); } catch (e: any) { error = e.message; }
        let sync = '';
        try { await thrown(); } catch (e: any) { sync = e.message; }
        let invalid = '';
        try { promisify(42 as any); } catch (e: any) { invalid = e.code; }
        export default { doubled: await double(21), error, sync, custom: (promisify(custom) as any)(), invalid };
    "#).await;
    assert_eq!(
        value,
        json!({"doubled": 42, "error": "no", "sync": "sync", "custom": "custom", "invalid": "ERR_INVALID_ARG_TYPE"})
    );
}

#[tokio::test]
async fn sync_waits_deliver_concurrent_responses_afterwards() {
    let value = execute(
        r#"
        import { tools } from 'bruh';
        import { exec, execSync } from 'node:child_process';
        const echoed = tools.echo({ a: 1 });
        const background = new Promise(resolve => exec('printf bg', (e, out) => resolve(out)));
        const slept = execSync('sleep 0.4; printf slept', { encoding: 'utf8' });
        export default { slept, echoed: await echoed, background: await background };
    "#,
        processes(false),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        value.value,
        json!({"slept": "slept", "echoed": {"a": 1}, "background": "bg"})
    );
}

#[tokio::test]
async fn wall_time_interrupts_a_sync_wait_and_kills_the_child() {
    let host = processes(false);
    let started = Instant::now();
    let error = execute(
        "import { execSync } from 'node:child_process'; try { execSync('sleep 30 & echo $! > pid; sleep 30'); } catch {} export default 'caught';",
        host.clone(),
        Limits {
            // Long enough that the realm boots and the shell writes its pid file
            // first, however loaded the machine; the child sleeps far longer.
            wall_time: Duration::from_secs(3),
            ..Limits::default()
        },
    )
    .await
    .unwrap_err();
    assert!(error.0.contains("wall time"), "{}", error.0);
    assert!(started.elapsed() < Duration::from_secs(20));
    let pid = std::fs::read_to_string(host.cwd.path().join("pid")).unwrap();
    assert!(gone(&pid).await, "child outlived the script's wall time");
}

#[tokio::test]
async fn cancelling_the_script_kills_sync_and_async_children() {
    for source in [
        "import { execSync } from 'node:child_process'; execSync('sleep 30 & echo $! > pid.tmp; mv pid.tmp pid; sleep 30');",
        "import { exec } from 'node:child_process'; await new Promise(r => exec('sleep 30 & echo $! > pid.tmp; mv pid.tmp pid; sleep 30', r));",
    ] {
        let host = processes(false);
        let marker: PathBuf = host.cwd.path().join("pid");
        let work = tokio::spawn({
            let host = host.clone();
            async move { execute(source, host, Limits::default()).await }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "child never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        work.abort();
        assert!(work.await.unwrap_err().is_cancelled());
        let pid = std::fs::read_to_string(&marker).unwrap();
        assert!(gone(&pid).await, "cancellation orphaned a child: {source}");
    }
}

#[tokio::test]
async fn spawn_streams_stdin_and_output_and_reports_exit_then_close() {
    let host = processes(false);
    let value = run(r#"
        import { spawn } from 'node:child_process';
        const events: string[] = [];
        let out = '', err = '';
        const child = spawn('/bin/sh', ['-c', 'read a; echo "got $a"; read b; echo "and $b"; echo oops >&2; exit 4']);
        child.on('spawn', () => events.push('spawn'));
        child.stdout.setEncoding('utf8');
        child.stdout.on('data', (d: string) => { out += d; if (d.startsWith('got')) child.stdin.end('second\n'); });
        child.stderr.on('data', (d: Buffer) => { err += d.toString(); });
        child.on('exit', (code, signal) => events.push(`exit ${code} ${signal}`));
        child.stdin.write('first\n');
        const closed = await new Promise(resolve => child.on('close', (code, signal) => resolve([code, signal])));
        events.push('close');
        export default { events, out, err, closed, exitCode: child.exitCode, signalCode: child.signalCode, pid: typeof child.pid };
    "#, host.clone()).await;
    assert_eq!(
        value,
        json!({
            "events": ["spawn", "exit 4 null", "close"],
            "out": "got first\nand second\n", "err": "oops\n", "closed": [4, null],
            "exitCode": 4, "signalCode": null, "pid": "number",
        })
    );
    assert_eq!(host.calls.lock().unwrap()[0].0, "child_process.spawn");
}

#[tokio::test]
async fn kill_signals_the_group_and_unref_lets_the_script_end() {
    let host = processes(false);
    let started = Instant::now();
    let value = run(r#"
        import { spawn } from 'node:child_process';
        const child = spawn('/bin/sh', ['-c', 'sleep 30 & echo $! > pid; wait']);
        await new Promise(resolve => child.on('spawn', resolve));
        await new Promise(resolve => setTimeout(resolve, 200));
        const killed = child.kill();
        const exit = await new Promise(resolve => child.on('exit', (code, signal) => resolve([code, signal])));
        const again = child.kill();
        // Unreferenced and with nothing piped, it keeps nothing alive.
        spawn('sleep', ['30'], { stdio: 'ignore' }).unref();
        export default { killed, exit, killedFlag: child.killed, again };
    "#, host.clone()).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(
        value,
        json!({"killed": true, "exit": [null, "SIGTERM"], "killedFlag": true, "again": false})
    );
    let pid = std::fs::read_to_string(host.cwd.path().join("pid")).unwrap();
    assert!(gone(&pid).await, "kill left the group's background member");
}

#[tokio::test]
async fn one_childs_pipe_is_anothers_stdio() {
    let value = node(
        r#"
        import { spawn } from 'node:child_process';
        const closed = (child: any) => new Promise(resolve => child.on('close', resolve));
        // printf | sort
        const source = spawn('printf', ['b\na\nc\n']);
        const sort = spawn('sort', [], { stdio: [source.stdout, 'pipe', 'pipe'] });
        let sorted = '';
        sort.stdout.on('data', (d: Buffer) => { sorted += d; });
        // Two children's output into a third's stdin.
        const sink = spawn('cat', { stdio: ['pipe', 'pipe', 'inherit'] });
        let merged = '';
        sink.stdout.on('data', (d: Buffer) => { merged += d; });
        const a = spawn('echo', ['a'], { stdio: ['ignore', sink.stdin, 'inherit'] });
        const b = spawn('echo', ['b'], { stdio: ['ignore', sink.stdin, 'inherit'] });
        await Promise.all([closed(sort), closed(a), closed(b)]);
        sink.stdin.end();
        await closed(sink);
        export default { sorted, merged: merged.split('\n').sort().join(',') };
    "#,
    )
    .await;
    assert_eq!(value, json!({"sorted": "a\nb\nc\n", "merged": ",a,b"}));
}

/// The child's read is a barrier: no output can arrive before the parent has
/// closed its handles. Both streams exceed a pipe chunk, so retaining only an
/// early write cannot accidentally pass.
#[tokio::test]
async fn async_spawn_numeric_fds_survive_immediate_parent_close() {
    let host = processes(false);
    let value = run(r#"
        import { spawn } from 'node:child_process';
        import * as fs from 'node:fs';
        const out = fs.openSync('stdout', 'w');
        const err = fs.openSync('stderr', 'w');
        const child = spawn('/bin/sh', ['-c',
            'IFS= read -r go; i=0; while [ "$i" -lt 128 ]; do printf %s "$1"; printf %s "$2" >&2; i=$((i+1)); done',
            'sh', 'out:' + 'o'.repeat(1024) + '\n', 'err:' + 'e'.repeat(1024) + '\n',
        ], { stdio: ['pipe', out, err] });
        fs.closeSync(out);
        fs.closeSync(err);
        child.stdin.end('go\n');
        export default await new Promise(resolve => child.on('close', (code, signal) => resolve([code, signal])));
    "#, host.clone()).await;
    assert_eq!(value, json!([0, null]));
    for (path, chunk) in [
        ("stdout", format!("out:{}\n", "o".repeat(1024))),
        ("stderr", format!("err:{}\n", "e".repeat(1024))),
    ] {
        let written = std::fs::read_to_string(host.cwd.path().join(path)).unwrap();
        let expected = chunk.repeat(128);
        assert_eq!(
            written.len(),
            expected.len(),
            "{path} output was lost or truncated"
        );
        assert!(written == expected, "{path} output was corrupted");
    }
    assert!(
        host.open_files.lock().unwrap().is_empty(),
        "child output handles leaked"
    );
}

#[tokio::test]
async fn async_spawn_numeric_fds_keep_unlinked_files_not_replacements() {
    let host = processes(false);
    let value = run(r#"
        import { spawn } from 'node:child_process';
        import * as fs from 'node:fs';
        const out = fs.openSync('stdout', 'w');
        const err = fs.openSync('stderr', 'w');
        fs.linkSync('stdout', 'kept-stdout');
        fs.linkSync('stderr', 'kept-stderr');
        const child = spawn('/bin/sh', ['-c',
            'IFS= read -r go; printf child-out; printf child-err >&2',
        ], { stdio: ['pipe', out, err] });
        fs.closeSync(out);
        fs.closeSync(err);
        fs.unlinkSync('stdout');
        fs.unlinkSync('stderr');
        fs.writeFileSync('stdout', 'replacement-out');
        fs.writeFileSync('stderr', 'replacement-err');
        // Newly opened parent files must not inherit a closed handle's sink.
        const unrelated = fs.openSync('unrelated', 'w');
        fs.writeSync(unrelated, 'parent-before');
        child.stdin.end('go\n');
        const closed = await new Promise(resolve => child.on('close', (code, signal) => resolve([code, signal])));
        fs.writeSync(unrelated, '-after');
        fs.closeSync(unrelated);
        export default closed;
    "#, host.clone()).await;
    assert_eq!(value, json!([0, null]));
    for (path, expected) in [
        ("kept-stdout", "child-out"),
        ("kept-stderr", "child-err"),
        ("stdout", "replacement-out"),
        ("stderr", "replacement-err"),
        ("unrelated", "parent-before-after"),
    ] {
        assert_eq!(
            std::fs::read_to_string(host.cwd.path().join(path)).unwrap(),
            expected,
            "{path}"
        );
    }
    assert!(
        host.open_files.lock().unwrap().is_empty(),
        "child output handles leaked"
    );
}

#[tokio::test]
async fn async_spawn_numeric_fds_share_stdout_stderr_and_parent_offset() {
    let host = processes(false);
    let value = run(r#"
        import { spawn } from 'node:child_process';
        import * as fs from 'node:fs';
        fs.writeFileSync('shared', '0123456789');
        const fd = fs.openSync('shared', 'r+');
        fs.readSync(fd, Buffer.alloc(3), 0, 3, null);
        // An explicit position does not advance the shared current offset.
        fs.writeSync(fd, 'X', 9);
        const child = spawn('/bin/sh', ['-c',
            'IFS= read -r go; printf OO; printf EE >&2',
        ], { stdio: ['pipe', fd, fd] });
        fs.writeSync(fd, 'Q');
        child.stdin.end('go\n');
        const closed = await new Promise(resolve => child.on('close', (code, signal) => resolve([code, signal])));
        // Child writes must have advanced the parent's offset too.
        fs.writeSync(fd, 'T');
        fs.closeSync(fd);
        export default closed;
    "#, host.clone()).await;
    assert_eq!(value, json!([0, null]));
    let written = std::fs::read(host.cwd.path().join("shared")).unwrap();
    assert_eq!(written.len(), 10);
    assert_eq!(&written[..4], b"012Q");
    assert_eq!(&written[8..], b"TX");
    // Separate host pipes do not promise stdout/stderr delivery order.
    let mut streams = written[4..8].to_vec();
    streams.sort_unstable();
    assert_eq!(streams, b"EEOO");
    assert!(
        host.open_files.lock().unwrap().is_empty(),
        "child output handles leaked"
    );
}

#[tokio::test]
async fn async_spawn_numeric_fds_preserve_append_after_parent_close() {
    let host = processes(false);
    // The parent's writes take no position: Linux appends a positioned write
    // to an O_APPEND file, macOS writes it at the position.
    let value = run(r#"
        import { spawn } from 'node:child_process';
        import * as fs from 'node:fs';
        fs.writeFileSync('append', 'seed');
        const fd = fs.openSync('append', 'a');
        fs.writeSync(fd, 'P');
        const child = spawn('/bin/sh', ['-c',
            'IFS= read -r go; printf OO; printf EE >&2',
        ], { stdio: ['pipe', fd, fd] });
        fs.writeSync(fd, 'Q');
        fs.closeSync(fd);
        child.stdin.end('go\n');
        export default await new Promise(resolve => child.on('close', (code, signal) => resolve([code, signal])));
    "#, host.clone()).await;
    assert_eq!(value, json!([0, null]));
    let written = std::fs::read(host.cwd.path().join("append")).unwrap();
    assert_eq!(written.len(), 10);
    assert_eq!(&written[..6], b"seedPQ");
    let mut streams = written[6..].to_vec();
    streams.sort_unstable();
    assert_eq!(streams, b"EEOO");
    assert!(
        host.open_files.lock().unwrap().is_empty(),
        "child output handles leaked"
    );
}

#[tokio::test]
async fn async_spawn_numeric_fds_release_child_handles_on_failure_and_denial() {
    for refuse in [false, true] {
        let host = processes(refuse);
        let value = run(r#"
            import { spawn } from 'node:child_process';
            import * as fs from 'node:fs';
            const fd = fs.openSync('output', 'w');
            const child = spawn('bruh-no-such-program', [], { stdio: ['ignore', fd, fd] });
            const events: string[] = [];
            let code = '';
            child.on('spawn', () => events.push('spawn'));
            child.on('error', error => { code = error.code; events.push('error'); });
            await new Promise(resolve => child.on('close', () => { events.push('close'); resolve(null); }));
            // Cleanup owns only its duplicates, never the caller's handle.
            fs.writeSync(fd, 'parent-still-open');
            fs.closeSync(fd);
            export default { code, events };
        "#, host.clone()).await;
        assert_eq!(
            value,
            json!({
                "code": if refuse { "ERR_ACCESS_DENIED" } else { "ENOENT" },
                "events": ["error", "close"],
            })
        );
        assert_eq!(
            std::fs::read_to_string(host.cwd.path().join("output")).unwrap(),
            "parent-still-open"
        );
        assert!(
            host.open_files.lock().unwrap().is_empty(),
            "failed spawn leaked child output handles (refuse={refuse})"
        );
        assert_eq!(host.calls.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn async_spawn_numeric_fds_release_partial_mapping_and_rejected_options() {
    let host = processes(false);
    let value = run(
        r#"
        import { spawn } from 'node:child_process';
        import * as fs from 'node:fs';
        const fd = fs.openSync('output', 'w');
        const thrown = (options: object) => {
            try { spawn('touch', ['spawned'], options); return null; }
            catch (error: any) { return error.code; }
        };
        const mapping = thrown({ stdio: ['ignore', fd, 999999] });
        const credentials = thrown({ stdio: ['ignore', fd, fd], uid: process.getuid() + 1 });
        fs.writeSync(fd, 'parent-still-open');
        fs.closeSync(fd);
        export default [mapping, credentials];
    "#,
        host.clone(),
    )
    .await;
    assert_eq!(value, json!(["ENOTSUP", "EPERM"]));
    assert_eq!(
        std::fs::read_to_string(host.cwd.path().join("output")).unwrap(),
        "parent-still-open"
    );
    assert!(
        host.open_files.lock().unwrap().is_empty(),
        "rejected spawn leaked child output handles"
    );
    assert!(host.calls.lock().unwrap().is_empty());
    assert!(!host.cwd.path().join("spawned").exists());
}

#[tokio::test]
async fn async_spawn_numeric_fds_release_partial_duplicates_on_dup_failure() {
    let host = processes(false);
    *host.dup_budget.lock().unwrap() = Some((
        1,
        fs_op::Error::Os {
            errno: libc::EMFILE,
            syscall: "dup",
            path: None,
            dest: None,
        },
    ));
    let value = run(
        r#"
        import { spawn } from 'node:child_process';
        import * as fs from 'node:fs';
        const fd = fs.openSync('output', 'w');
        let code = '';
        const events: string[] = [];
        const child = spawn('touch', ['spawned'], { stdio: ['ignore', fd, fd] });
        child.on('spawn', () => events.push('spawn'));
        child.on('exit', () => events.push('exit'));
        child.on('error', error => { code = error.code; events.push('error'); });
        await new Promise(resolve => child.on('close', () => { events.push('close'); resolve(null); }));
        fs.writeSync(fd, 'parent-still-open');
        fs.closeSync(fd);
        export default { code, events };
    "#,
        host.clone(),
    )
    .await;
    assert_eq!(
        value,
        json!({ "code": "EMFILE", "events": ["error", "close"] })
    );
    assert_eq!(
        host.dup_budget
            .lock()
            .unwrap()
            .as_ref()
            .map(|(remaining, _)| *remaining),
        Some(0),
        "first output handle was not duplicated"
    );
    assert_eq!(
        std::fs::read_to_string(host.cwd.path().join("output")).unwrap(),
        "parent-still-open"
    );
    assert!(
        host.open_files.lock().unwrap().is_empty(),
        "failed dup leaked a previous child output handle"
    );
    assert!(host.calls.lock().unwrap().is_empty());
    assert!(!host.cwd.path().join("spawned").exists());
}

#[tokio::test]
async fn async_spawn_numeric_fds_release_partial_duplicates_on_dup_denial() {
    let host = processes(false);
    *host.dup_budget.lock().unwrap() =
        Some((1, fs_op::Error::Denied("test duplication refused".into())));
    let value = run(
        r#"
        import { spawn } from 'node:child_process';
        import * as fs from 'node:fs';
        const out = fs.openSync('stdout', 'w');
        const err = fs.openSync('stderr', 'w');
        const events: string[] = [];
        let failure: any;
        const child = spawn('touch', ['spawned'], { stdio: ['ignore', out, err] });
        child.on('spawn', () => events.push('spawn'));
        child.on('exit', () => events.push('exit'));
        child.on('error', error => {
            failure = [error.code, error.permission, error.message];
            events.push('error');
        });
        await new Promise(resolve => child.on('close', () => { events.push('close'); resolve(null); }));
        fs.writeSync(out, 'parent-out-still-open');
        fs.writeSync(err, 'parent-err-still-open');
        fs.closeSync(out);
        fs.closeSync(err);
        export default { failure, events };
    "#,
        host.clone(),
    )
    .await;
    assert_eq!(
        value,
        json!({
            "failure": ["ERR_ACCESS_DENIED", "ChildProcess", "test duplication refused"],
            "events": ["error", "close"],
        })
    );
    assert_eq!(
        host.dup_budget
            .lock()
            .unwrap()
            .as_ref()
            .map(|(remaining, _)| *remaining),
        Some(0),
        "first output handle was not duplicated"
    );
    for (path, expected) in [
        ("stdout", "parent-out-still-open"),
        ("stderr", "parent-err-still-open"),
    ] {
        assert_eq!(
            std::fs::read_to_string(host.cwd.path().join(path)).unwrap(),
            expected
        );
    }
    assert!(
        host.open_files.lock().unwrap().is_empty(),
        "denied dup leaked a previous child output handle"
    );
    assert!(host.calls.lock().unwrap().is_empty());
    assert!(!host.cwd.path().join("spawned").exists());
}

#[tokio::test]
async fn async_spawn_numeric_fds_release_duplicates_when_native_spawn_throws() {
    let host = processes(false);
    *host.dup_budget.lock().unwrap() = Some((
        2,
        fs_op::Error::Denied("unexpected third duplication".into()),
    ));
    let value = run(
        r#"
        import { spawn } from 'node:child_process';
        import * as fs from 'node:fs';
        const out = fs.openSync('stdout', 'w');
        const err = fs.openSync('stderr', 'w');
        const natives = globalThis.__realm.env.natives;
        const original = natives.childSync;
        const sentinel = new Error('native spawn sentinel');
        let caught = false, entered = 0;
        natives.childSync = () => { entered++; throw sentinel; };
        try { spawn('touch', ['spawned'], { stdio: ['ignore', out, err] }); }
        catch (error) { caught = error === sentinel; }
        finally { natives.childSync = original; }
        fs.writeSync(out, 'parent-out-still-open');
        fs.writeSync(err, 'parent-err-still-open');
        fs.closeSync(out);
        fs.closeSync(err);
        export default { caught, entered };
    "#,
        host.clone(),
    )
    .await;
    assert_eq!(value, json!({ "caught": true, "entered": 1 }));
    assert_eq!(
        host.dup_budget
            .lock()
            .unwrap()
            .as_ref()
            .map(|(remaining, _)| *remaining),
        Some(0),
        "both output handles must be duplicated before native spawn"
    );
    for (path, expected) in [
        ("stdout", "parent-out-still-open"),
        ("stderr", "parent-err-still-open"),
    ] {
        assert_eq!(
            std::fs::read_to_string(host.cwd.path().join(path)).unwrap(),
            expected
        );
    }
    assert!(
        host.open_files.lock().unwrap().is_empty(),
        "native spawn exception leaked child output handles"
    );
    assert!(host.calls.lock().unwrap().is_empty());
    assert!(!host.cwd.path().join("spawned").exists());
}

async fn assert_denied_dup_ends_output_pipe(file_first: bool) {
    let host = processes(false);
    *host.dup_budget.lock().unwrap() =
        Some((0, fs_op::Error::Denied("test duplication refused".into())));
    let source = format!(
        "const fileFirst = {file_first};\n{}",
        r#"
        import { spawn } from 'node:child_process';
        import * as fs from 'node:fs';
        const fd = fs.openSync('output', 'w');
        const events: string[] = [];
        let failure: any;
        const stdio = fileFirst ? ['ignore', fd, 'pipe'] : ['ignore', 'pipe', fd];
        const child = spawn('touch', ['spawned'], { stdio });
        child.on('spawn', () => events.push('spawn'));
        child.on('exit', () => events.push('exit'));
        child.on('error', error => {
            failure = [error.code, error.permission, error.message];
            events.push('error');
        });
        await new Promise(resolve => child.on('close', () => { events.push('close'); resolve(null); }));
        fs.writeSync(fd, 'parent-still-open');
        fs.closeSync(fd);
        export default { failure, events };
    "#
    );
    let execution = execute(
        &source,
        host.clone(),
        Limits {
            wall_time: Duration::from_secs(60),
            ..Limits::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        execution.value,
        json!({
            "failure": ["ERR_ACCESS_DENIED", "ChildProcess", "test duplication refused"],
            "events": ["error", "close"],
        })
    );
    assert_eq!(
        std::fs::read_to_string(host.cwd.path().join("output")).unwrap(),
        "parent-still-open"
    );
    assert!(
        host.open_files.lock().unwrap().is_empty(),
        "denied dup left output handles open"
    );
    assert!(host.calls.lock().unwrap().is_empty());
    assert!(!host.cwd.path().join("spawned").exists());
}

#[tokio::test]
async fn async_spawn_numeric_fds_dup_denial_ends_piped_stdout() {
    assert_denied_dup_ends_output_pipe(false).await;
}

#[tokio::test]
async fn async_spawn_numeric_fds_dup_denial_ends_piped_stderr() {
    assert_denied_dup_ends_output_pipe(true).await;
}

#[tokio::test]
async fn async_spawn_numeric_fds_release_first_duplicate_when_second_dup_native_throws() {
    let host = processes(false);
    *host.dup_budget.lock().unwrap() = Some((
        1,
        fs_op::Error::Denied("unexpected second host duplication".into()),
    ));
    let value = run(
        r#"
        import { spawn } from 'node:child_process';
        import * as fs from 'node:fs';
        const out = fs.openSync('stdout', 'w');
        const err = fs.openSync('stderr', 'w');
        const natives = globalThis.__realm.env.natives;
        const original = natives.fsSync;
        const sentinel = new Error('native duplication sentinel');
        let caught = false, attempts = 0;
        natives.fsSync = (...args) => {
            const request = JSON.parse(args[0]);
            if (request.op === 'dup' && ++attempts === 2) throw sentinel;
            return original(...args);
        };
        try { spawn('touch', ['spawned'], { stdio: ['ignore', out, err] }); }
        catch (error) { caught = error === sentinel; }
        finally { natives.fsSync = original; }
        fs.writeSync(out, 'parent-out-still-open');
        fs.writeSync(err, 'parent-err-still-open');
        fs.closeSync(out);
        fs.closeSync(err);
        export default { caught, attempts };
    "#,
        host.clone(),
    )
    .await;
    assert_eq!(value, json!({ "caught": true, "attempts": 2 }));
    assert_eq!(
        host.dup_budget
            .lock()
            .unwrap()
            .as_ref()
            .map(|(remaining, _)| *remaining),
        Some(0),
        "first output handle must be duplicated before second native dup throws"
    );
    for (path, expected) in [
        ("stdout", "parent-out-still-open"),
        ("stderr", "parent-err-still-open"),
    ] {
        assert_eq!(
            std::fs::read_to_string(host.cwd.path().join(path)).unwrap(),
            expected
        );
    }
    assert!(
        host.open_files.lock().unwrap().is_empty(),
        "native dup exception leaked first output handle"
    );
    assert!(host.calls.lock().unwrap().is_empty());
    assert!(!host.cwd.path().join("spawned").exists());
}

#[tokio::test]
async fn unavailable_native_spawn_ends_output_pipes() {
    let host = processes(false);
    let execution = execute(
        r#"
        import { spawn } from 'node:child_process';
        const natives = globalThis.__realm.env.natives;
        const original = natives.childSync;
        let result: any;
        natives.childSync = undefined;
        try {
            const events: string[] = [];
            let failure: any;
            const child = spawn('touch', ['spawned'], { stdio: ['ignore', 'pipe', 'pipe'] });
            child.on('spawn', () => events.push('spawn'));
            child.on('exit', () => events.push('exit'));
            child.on('error', error => {
                failure = [error.code, error.permission, error.message];
                events.push('error');
            });
            await new Promise(resolve => child.on('close', () => { events.push('close'); resolve(null); }));
            result = { failure, events, ended: [child.stdout.readableEnded, child.stderr.readableEnded] };
        } finally {
            natives.childSync = original;
        }
        export default result;
        "#,
        host.clone(),
        Limits {
            wall_time: Duration::from_secs(60),
            ..Limits::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        execution.value,
        json!({
            "failure": ["ERR_ACCESS_DENIED", "ChildProcess", "child processes are not available here"],
            "events": ["error", "close"],
            "ended": [true, true],
        })
    );
    assert!(host.open_files.lock().unwrap().is_empty());
    assert!(host.calls.lock().unwrap().is_empty());
    assert!(!host.cwd.path().join("spawned").exists());
}

#[tokio::test]
async fn inherited_output_goes_to_the_scripts_logs() {
    let execution = execute(
        r#"
        import { spawn, execSync } from 'node:child_process';
        execSync('echo sync', { stdio: 'inherit' });
        await new Promise(resolve => spawn('sh', ['-c', 'echo async'], { stdio: 'inherit' }).on('close', resolve));
        "#,
        processes(false),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(execution.logs, ["sync", "async"]);
}

#[tokio::test]
async fn a_refused_spawn_emits_access_denied_and_starts_nothing() {
    let host = processes(true);
    let value = run(r#"
        import { spawn, spawnSync } from 'node:child_process';
        const child = spawn('touch', ['spawned']);
        const events: string[] = [];
        child.on('spawn', () => events.push('spawn'));
        const error: any = await new Promise(resolve => child.on('error', resolve));
        let sync: any;
        try { spawnSync('touch', ['spawned']); } catch (e) { sync = e; }
        export default { events, async: [error.code, error.message, child.pid], sync: [sync.code, sync.message] };
    "#, host.clone()).await;
    assert_eq!(
        value,
        json!({
            "events": [],
            "async": ["ERR_ACCESS_DENIED", "tool call blocked: classifier judged the call risky", null],
            "sync": ["ERR_ACCESS_DENIED", "tool call blocked: classifier judged the call risky"],
        })
    );
    assert!(!host.cwd.path().join("spawned").exists());
}

#[tokio::test]
async fn secret_guard_blocks_active_handles_in_fs_and_child_process_and_allows_inert_strings() {
    use bruh_core::execution::Coordinator;
    use bruh_core::tool::Tool;

    const ACTIVE: &str = "bruh_secret_live9a8b/password";
    const INERT: &str = "bruh_secret_example/password";

    let guard: SecretHandleCheck = Arc::new(|text| text.contains("bruh_secret_live9a8b/"));

    let host = processes(false);
    let script = format!(
        r#"
        import * as fs from 'node:fs';
        import {{ execSync, spawn }} from 'node:child_process';
        import {{ tools }} from 'bruh';

        const ACTIVE = {active:?};
        const INERT = {inert:?};

        const catchCode = (fn: () => unknown) => {{
            try {{ fn(); return null; }} catch (e: any) {{ return e.code; }}
        }};

        // 1. Active handle blocked in fs.writeFileSync, fs.readFileSync, fs.watch
        const writeFileCode = catchCode(() => fs.writeFileSync('blocked.txt', ACTIVE));
        const readFileCode = catchCode(() => fs.readFileSync(ACTIVE, 'utf8'));
        const watchCode = catchCode(() => fs.watch(ACTIVE));

        // 2. Active handle blocked in child_process.execSync (command, input, env)
        const execCmdCode = catchCode(() => execSync(`echo ${{ACTIVE}}`));
        const execInputCode = catchCode(() => execSync('cat', {{ input: ACTIVE }}));
        const execEnvCode = catchCode(() => execSync('env', {{ env: {{ SECRET: ACTIVE }} }}));

        // 3. Active handle blocked in child_process.spawn (args and env)
        const spawnArgCode = await new Promise(resolve => {{
            const child = spawn('echo', [ACTIVE]);
            child.on('error', (e: any) => resolve(e.code));
        }});
        const spawnEnvCode = await new Promise(resolve => {{
            const child = spawn('/usr/bin/env', [], {{ env: {{ SECRET: ACTIVE }} }});
            child.on('error', (e: any) => resolve(e.code));
        }});

        // 4. Active handle blocked in child.stdin.write
        const stdinWriteResult = await new Promise(resolve => {{
            const child = spawn('/bin/sh', ['-c', 'cat > stdin_out.txt']);
            let out = '';
            let stdinErrCode: string | null = null;
            let cbErrCode: string | null = null;
            child.stdin.on('error', (e: any) => {{ stdinErrCode = e.code; }});
            child.on('spawn', () => {{
                child.stdin.write(ACTIVE, (e: any) => {{ cbErrCode = e?.code ?? null; }});
            }});
            child.on('close', () => resolve({{ stdinErrCode, cbErrCode, out }}));
        }});

        // 5. Inert strings are NOT blocked in fs.writeFileSync or child_process.execSync
        fs.writeFileSync('inert.txt', INERT);
        const inertRead = fs.readFileSync('inert.txt', 'utf8');
        const inertExec = execSync(`printf %s ${{INERT}}`, {{ encoding: 'utf8' }});

        // 6. Regular tool calls (tools.echo) can still pass active handles through
        const toolEcho = await tools.echo({{ secret: ACTIVE }});

        export default {{
            writeFileCode,
            readFileCode,
            watchCode,
            execCmdCode,
            execInputCode,
            execEnvCode,
            spawnArgCode,
            spawnEnvCode,
            stdinWriteResult,
            inertRead,
            inertExec,
            toolEcho,
        }};
        "#,
        active = ACTIVE,
        inert = INERT,
    );

    let execution = execute_logged_with_guard(
        script.clone(),
        host.clone(),
        Limits::default(),
        Logs::default(),
        Some(guard.clone()),
    )
    .await
    .unwrap();

    assert_eq!(
        execution.value,
        json!({
            "writeFileCode": "ERR_ACCESS_DENIED",
            "readFileCode": "ERR_ACCESS_DENIED",
            "watchCode": "ERR_ACCESS_DENIED",
            "execCmdCode": "ERR_ACCESS_DENIED",
            "execInputCode": "ERR_ACCESS_DENIED",
            "execEnvCode": "ERR_ACCESS_DENIED",
            "spawnArgCode": "ERR_ACCESS_DENIED",
            "spawnEnvCode": "ERR_ACCESS_DENIED",
            "stdinWriteResult": {
                "stdinErrCode": "ERR_ACCESS_DENIED",
                "cbErrCode": "ERR_ACCESS_DENIED",
                "out": "",
            },
            "inertRead": INERT,
            "inertExec": INERT,
            "toolEcho": { "secret": ACTIVE },
        })
    );
    assert!(!host.cwd.path().join("blocked.txt").exists());
    assert_eq!(
        std::fs::read_to_string(host.cwd.path().join("inert.txt")).unwrap(),
        INERT
    );
    assert_eq!(
        std::fs::read_to_string(host.cwd.path().join("stdin_out.txt")).unwrap(),
        ""
    );
    // Only the cat spawn for stdin test and the inert printf execSync reached the host!
    {
        let calls = host.calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "unexpected host calls: {calls:?}");
        assert_eq!(calls[0].0, "child_process.spawn");
        assert_eq!(calls[1].0, "child_process.execSync");
    }

    // Also verify TypeScriptEngine::with_secret_guard and TypeScriptTool::with_secret_guard
    // preserve the guard across clones.
    let engine = TypeScriptEngine::default()
        .with_secret_guard(guard.clone())
        .clone();
    let engine_res = engine
        .execute(
            json!({
                "source": format!(
                    "import * as fs from 'node:fs'; try {{ fs.writeFileSync('e.txt', {ACTIVE:?}); return 'ok'; }} catch (e: any) {{ return e.code; }}"
                )
            }),
            host.clone(),
        )
        .await
        .unwrap();
    assert_eq!(engine_res["value"], json!("ERR_ACCESS_DENIED"));
    assert!(!host.cwd.path().join("e.txt").exists());

    let tool = TypeScriptTool::default().with_secret_guard(guard).clone();
    let tool_res = tool
        .coordinator()
        .unwrap()
        .execute(
            json!({
                "source": format!(
                    "import {{ execSync }} from 'node:child_process'; try {{ execSync('echo ' + {ACTIVE:?}); return 'ok'; }} catch (e: any) {{ return e.code; }}"
                )
            }),
            host.clone(),
        )
        .await
        .unwrap();
    assert_eq!(tool_res["value"], json!("ERR_ACCESS_DENIED"));
}

/// Run `PROBE_SCRIPT` against local processes and print its logs and value:
/// `PROBE_SCRIPT='...' cargo test -p bruh-script --lib child_probe -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "development probe"]
async fn child_probe() {
    let source = std::env::var("PROBE_SCRIPT").unwrap_or_default();
    match execute(&source, processes(false), Limits::default()).await {
        Ok(execution) => println!("{}\n=> {}", execution.logs.join("\n"), execution.value),
        Err(error) => println!("error: {}", error.0),
    }
}
