//! `internalBinding('fs')` over a host with this computer's filesystem, and
//! the gate: a refused operation is Node's ERR_ACCESS_DENIED and changes
//! nothing; relative paths resolve against the host's working directory.
use bruh_core::fs_op::{Access, Error, Files, Request, Response};
use std::path::PathBuf;
use std::sync::Arc;

/// A host whose filesystem is a directory on this computer; `read_only`
/// refuses everything that changes it, as an agent without `write` is.
struct LocalFs {
    cwd: PathBuf,
    files: Files,
    read_only: bool,
}

#[async_trait::async_trait]
impl crate::Host for LocalFs {
    fn operations(&self) -> Vec<crate::Operation> {
        Vec::new()
    }
    async fn call(&self, name: &str, _: serde_json::Value) -> Result<serde_json::Value, String> {
        Err(format!("no tool {name}"))
    }
    async fn fs(&self, request: Request) -> Result<Response, Error> {
        if self.read_only
            && request
                .admissions()
                .iter()
                .any(|(access, _)| *access == Access::Write)
        {
            return Err(Error::Denied(
                "changing files requires the write tool, which this agent is not allowed to use"
                    .into(),
            ));
        }
        let (cwd, files) = (self.cwd.clone(), self.files.clone());
        tokio::task::spawn_blocking(move || bruh_core::fs_op::run_local(request, &cwd, &files))
            .await
            .unwrap()
    }
    async fn watch(&self, path: PathBuf) -> Result<bruh_core::fs_op::Watch, Error> {
        bruh_core::fs_op::watch_local(&path, &self.cwd)
    }
    fn cwd(&self) -> Option<PathBuf> {
        Some(self.cwd.clone())
    }
}

async fn run(dir: &std::path::Path, read_only: bool, source: &str) -> serde_json::Value {
    let host: Arc<dyn crate::Host> = Arc::new(LocalFs {
        cwd: dir.to_path_buf(),
        files: Files::default(),
        read_only,
    });
    match crate::execute(source, host, crate::Limits::default()).await {
        Ok(execution) => execution.value,
        Err(error) => panic!("script failed: {error}"),
    }
}

/// Print what a conformance snippet prints in bruh:
/// `SNIPPET=fs-sync cargo test -p bruh-script --lib snippet -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "development probe"]
async fn snippet() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance");
    let name = std::env::var("SNIPPET").unwrap_or_else(|_| "fs-sync".into());
    let source = std::fs::read_to_string(dir.join(format!("{name}.mjs"))).unwrap();
    let host: Arc<dyn crate::Host> = Arc::new(LocalFs {
        cwd: dir,
        files: Files::default(),
        read_only: false,
    });
    let logs = crate::Logs::default();
    let result = crate::execute_logged(source, host, crate::Limits::default(), logs.clone()).await;
    println!("{}", logs.lock().unwrap().join("\n"));
    if let Err(error) = result {
        println!("<bruh: {error}>");
    }
}

const BINDING: &str = "const b = globalThis.__realm.internalBinding('fs'); const { Buffer } = globalThis.__realm.require('buffer');\n";

#[tokio::test]
async fn sync_calls_reach_the_host_relative_to_its_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    let value = run(
        dir.path(),
        false,
        &format!(
            "{BINDING}
            const fd = b.open('a.txt', 0o1101, 0o644);
            const ctx = {{}};
            const n = b.writeString(fd, 'héllo', null, 'utf8', undefined, ctx);
            b.close(fd);
            const text = b.readFileUtf8('a.txt', 0);
            const stat = b.stat('a.txt', false, undefined);
            const size = stat[8];
            const first = b.mkdir('d/e', 0o777, true);
            return [n, text, size, first, process.cwd() === {cwd:?}];",
            cwd = dir.path().to_string_lossy()
        ),
    )
    .await;
    assert_eq!(value, serde_json::json!([6, "héllo", 6, "d", true]));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "héllo"
    );
    assert!(dir.path().join("d/e").is_dir());
}

/// The example the script tool's description gives models must work as
/// written.
#[tokio::test]
async fn the_tool_descriptions_example_runs_as_written() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src/nested")).unwrap();
    std::fs::write(dir.path().join("src/a.ts"), "const oldName = 1;").unwrap();
    std::fs::write(dir.path().join("src/nested/b.ts"), "oldName(oldName);").unwrap();
    std::fs::write(dir.path().join("src/c.ts"), "unrelated").unwrap();
    let description = crate::TypeScriptTool::default().definition().description;
    let example = description
        .split("Example: ")
        .nth(1)
        .and_then(|rest| rest.split("\n\n").next())
        .expect("the description has an example");
    let mut changed: Vec<String> =
        serde_json::from_value(run(dir.path(), false, example).await).unwrap();
    changed.sort();
    assert_eq!(changed, ["src/a.ts", "src/nested/b.ts"]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/nested/b.ts")).unwrap(),
        "newName(newName);"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/c.ts")).unwrap(),
        "unrelated"
    );
}

#[tokio::test]
async fn errors_have_node_shapes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "x").unwrap();
    let value = run(
        dir.path(),
        false,
        &format!(
            "{BINDING}
            const show = (f) => {{ try {{ f(); return 'ok'; }} catch (e) {{ return [e.message, e.errno, e.code, e.syscall, e.path ?? null, e.dest ?? null]; }} }};
            return [
              show(() => b.open('nope', 0, 0)),
              show(() => b.mkdir('f', 0o777, false)),
              show(() => b.readdir('f', 'utf8', false)),
              show(() => b.rename('nope', 'other')),
              b.stat('nope', false, undefined, false) === undefined,
            ];"
        ),
    )
    .await;
    assert_eq!(
        value,
        serde_json::json!([
            [
                "ENOENT: no such file or directory, open 'nope'",
                -2,
                "ENOENT",
                "open",
                "nope",
                null
            ],
            [
                "EEXIST: file already exists, mkdir 'f'",
                -17,
                "EEXIST",
                "mkdir",
                "f",
                null
            ],
            [
                "ENOTDIR: not a directory, scandir 'f'",
                -20,
                "ENOTDIR",
                "scandir",
                "f",
                null
            ],
            [
                "ENOENT: no such file or directory, rename 'nope' -> 'other'",
                -2,
                "ENOENT",
                "rename",
                "nope",
                "other"
            ],
            true
        ])
    );
}

#[tokio::test]
async fn callbacks_complete_later_and_promises_settle() {
    let dir = tempfile::tempdir().unwrap();
    let value = run(
        dir.path(),
        false,
        &format!(
            "{BINDING}
            const order = [];
            const req = new b.FSReqCallback();
            const done = new Promise((resolve) => {{ req.oncomplete = (err, fd) => {{ order.push(err === null ? 'opened' : err.code); resolve(fd); }}; }});
            b.open('c.txt', 0o1101, 0o644, req);
            order.push('called');
            const fd = await done;
            const n = await b.writeBuffer(fd, Buffer.from('abc'), 0, 3, null, b.kUsePromises);
            const stats = await b.fstat(fd, true, b.kUsePromises);
            await b.close(fd, b.kUsePromises);
            let error;
            try {{ await b.open('missing/x', 0, 0, b.kUsePromises); }} catch (e) {{ error = e.code; }}
            return [order, n, stats instanceof BigInt64Array, Number(stats[8]), error];"
        ),
    )
    .await;
    assert_eq!(
        value,
        serde_json::json!([["called", "opened"], 3, true, 3, "ENOENT"])
    );
}

#[tokio::test]
async fn a_refused_write_throws_access_denied_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("keep"), "old").unwrap();
    let value = run(
        dir.path(),
        true,
        &format!(
            "{BINDING}
            const show = (f) => {{ try {{ f(); return 'ok'; }} catch (e) {{ return [e.code, e.permission, e.resource, e.message]; }} }};
            const req = new b.FSReqCallback();
            const later = new Promise((resolve) => {{ req.oncomplete = (err) => resolve(err.code); }});
            b.unlink('keep', req);
            return [
              show(() => b.writeFileUtf8('new', 'x', 0o1101, 0o644)),
              show(() => b.open('keep', 0o1001, 0)),
              b.readFileUtf8('keep', 0),
              await later,
              show(() => require('fs').rmSync('keep')),
              await require('fs/promises').writeFile('keep', 'new').catch((e) => e.permission),
            ];"
        ),
    )
    .await;
    let refused = "Access to this API has been restricted. changing files requires the write tool, which this agent is not allowed to use";
    assert_eq!(
        value,
        serde_json::json!([
            ["ERR_ACCESS_DENIED", "FileSystemWrite", "new", refused],
            ["ERR_ACCESS_DENIED", "FileSystemWrite", "keep", refused],
            "old",
            "ERR_ACCESS_DENIED",
            ["ERR_ACCESS_DENIED", "FileSystemWrite", "keep", refused],
            "FileSystemWrite"
        ])
    );
    assert!(!dir.path().join("new").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("keep")).unwrap(),
        "old"
    );
}

#[tokio::test]
async fn chdir_moves_the_scripts_directory_and_relative_paths_follow() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let real = std::fs::canonicalize(dir.path()).unwrap();
    let value = run(
        &real,
        false,
        "const fs = require('fs');
        process.chdir('sub');
        fs.writeFileSync('x.txt', 'here');
        const made = fs.mkdirSync('a/b', { recursive: true });
        let missing;
        try { fs.readFileSync('nope'); } catch (e) { missing = [e.path, e.message]; }
        let bad;
        try { process.chdir('none'); } catch (e) { bad = e.code; }
        return [process.cwd().endsWith('/sub'), made, missing, bad];",
    )
    .await;
    assert_eq!(
        value,
        serde_json::json!([
            true,
            "a",
            ["nope", "ENOENT: no such file or directory, open 'nope'"],
            "ENOENT"
        ])
    );
    assert_eq!(
        std::fs::read_to_string(real.join("sub/x.txt")).unwrap(),
        "here"
    );
}

#[tokio::test]
async fn fs_watch_reports_changes_through_the_host_and_stdio_fds_are_the_logs() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("w")).unwrap();
    let value = run(
        dir.path(),
        false,
        "const fs = require('fs');
        const seen = [];
        const watcher = fs.watch('w', (event, name) => {
          seen.push(`${event} ${name}`);
          if (seen.length === 1) { watcher.close(); }
        });
        setTimeout(() => fs.writeFileSync('w/f', 'x'), 20);
        await new Promise((resolve) => watcher.on('close', resolve));
        fs.writeSync(1, 'to stdout\\n');
        const st = fs.fstatSync(0);
        return [seen, st.isCharacterDevice()];",
    )
    .await;
    assert_eq!(value, serde_json::json!([["rename f"], true]));
}

#[tokio::test]
async fn a_watch_is_refused_without_read() {
    struct NoRead;
    #[async_trait::async_trait]
    impl crate::Host for NoRead {
        fn operations(&self) -> Vec<crate::Operation> {
            Vec::new()
        }
        async fn call(
            &self,
            name: &str,
            _: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            Err(format!("no tool {name}"))
        }
        async fn watch(&self, _: PathBuf) -> Result<bruh_core::fs_op::Watch, Error> {
            Err(Error::Denied(
                "reading files requires the read tool, which this agent is not allowed to use"
                    .into(),
            ))
        }
    }
    let host: Arc<dyn crate::Host> = Arc::new(NoRead);
    let execution = crate::execute(
        "try { require('fs').watch('.'); return 'watching'; } catch (e) { return [e.code, e.permission, e.resource]; }",
        host,
        crate::Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        execution.value,
        serde_json::json!(["ERR_ACCESS_DENIED", "FileSystemRead", "."])
    );
}

#[tokio::test]
async fn host_fs_reads_are_bounded_by_heap_limit_and_do_not_hang_on_fifos() {
    struct RecordingFs {
        cwd: PathBuf,
        files: Files,
        max_read_len: std::sync::Mutex<usize>,
    }
    #[async_trait::async_trait]
    impl crate::Host for RecordingFs {
        fn operations(&self) -> Vec<crate::Operation> {
            Vec::new()
        }
        async fn call(
            &self,
            name: &str,
            _: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            Err(format!("no tool {name}"))
        }
        async fn fs(&self, request: Request) -> Result<Response, Error> {
            if let Request::Read { length, .. } = &request {
                let mut max = self.max_read_len.lock().unwrap();
                *max = (*max).max(*length);
            }
            let (cwd, files) = (self.cwd.clone(), self.files.clone());
            tokio::task::spawn_blocking(move || bruh_core::fs_op::run_local(request, &cwd, &files))
                .await
                .unwrap()
        }
        fn cwd(&self) -> Option<PathBuf> {
            Some(self.cwd.clone())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    // 1. Sparse file larger than heap_bytes (16 MiB > 8 MiB) fails via fstat without reading it.
    let huge = dir.path().join("huge.log");
    std::fs::File::create(&huge)
        .unwrap()
        .set_len(16 * 1024 * 1024)
        .unwrap();
    std::fs::write(dir.path().join("small.txt"), "hello").unwrap();

    // 2. A FIFO with no writer must not wedge a spawn_blocking thread.
    let fifo = dir.path().join("pipe.fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

    let host = Arc::new(RecordingFs {
        cwd: dir.path().to_path_buf(),
        files: Files::default(),
        max_read_len: std::sync::Mutex::new(0),
    });
    let limits = crate::Limits {
        heap_bytes: 8 * 1024 * 1024,
        wall_time: std::time::Duration::from_secs(5),
        ..crate::Limits::default()
    };
    let value = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        crate::execute(
            "const fs = require('fs');
            const binding = process.binding('fs');
            let hugeCode = null;
            try { fs.readFileSync('huge.log', 'utf8'); } catch (e) { hugeCode = e.code; }
            const fifoData = fs.readFileSync('pipe.fifo', 'utf8');
            const fd = fs.openSync('small.txt', 'r');
            const buf = Buffer.alloc(8);
            let hugeBindingRead = null;
            try { binding.read(fd, buf, 0, 2 ** 62, null); } catch (e) { hugeBindingRead = e.code || e.message; }
            let devZeroErr = null;
            if (fs.existsSync('/dev/zero')) {
              // QuickJS throws null when even the out-of-memory error cannot
              // be allocated; how close to the limit that happens depends on
              // how much the realm itself holds.
              try { fs.readFileSync('/dev/zero', 'utf8'); } catch (e) { devZeroErr = e === null ? 'out of memory' : e.code ?? e.message; }
            }
            fs.closeSync(fd);
            return { hugeCode, fifoData, hugeBindingRead, devZeroErr };",
            host.clone(),
            limits,
        ),
    )
    .await
    .expect("fs reads hung (e.g. on FIFO)")
    .unwrap()
    .value;

    assert!(*host.max_read_len.lock().unwrap() <= 512 * 1024);
    assert_eq!(value["hugeCode"], "ERR_FS_FILE_TOO_LARGE");
    assert_eq!(value["fifoData"], "");
    assert_eq!(value["hugeBindingRead"], "ERR_OUT_OF_RANGE");
    if std::path::Path::new("/dev/zero").exists() {
        let err = value["devZeroErr"].as_str().unwrap();
        assert!(
            err == "ERR_FS_FILE_TOO_LARGE" || err.contains("out of memory"),
            "{err}"
        );
    }
}
