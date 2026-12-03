//! Node's `buffer`, `string_decoder` and `TextEncoder`/`TextDecoder` over
//! the bindings in `buffer.rs` and `encoding.rs`, checked against what Node
//! v26 prints for the same code.
use super::tests::eval;

/// Run one of Node's test files with `node_test_shim.js` standing in for
/// test/common and assert: `ok`, `skip: …`, or the failure.
fn run_node_test(source: &str) -> Result<String, String> {
    let rt = rquickjs::Runtime::new().unwrap();
    rt.set_memory_limit(512 << 20);
    rt.set_max_stack_size(4 << 20);
    let ctx = rquickjs::Context::full(&rt).unwrap();
    ctx.with(|ctx| {
        let shown = |error: rquickjs::Error| {
            let caught = ctx.catch();
            match caught.as_exception() {
                Some(e) => format!(
                    "{}\n{}",
                    e.message().unwrap_or_default(),
                    e.stack().unwrap_or_default()
                ),
                None => format!("{error}: {caught:?}"),
            }
        };
        super::boot(&ctx).map_err(shown)?;
        let shim: rquickjs::Object = ctx.eval(include_str!("node_test_shim.js")).map_err(shown)?;
        let run: rquickjs::Function = shim.get("run").map_err(shown)?;
        let outcome: String = run.call((source,)).map_err(shown)?;
        while ctx.execute_pending_job() {}
        let caught = ctx.catch();
        if let Some(e) = caught.as_exception() {
            return Err(format!("in a job: {}", e.message().unwrap_or_default()));
        }
        if outcome != "ok" {
            return Ok(outcome);
        }
        let finish: rquickjs::Function = shim.get("finish").map_err(shown)?;
        finish.call::<_, String>(()).map_err(shown)
    })
}

/// Node's own tests for these modules, from a Node checkout:
/// `NODE_TEST_DIR=~/src/node/test cargo test -p bruh-script node_buffer_suite -- --ignored --nocapture`.
#[test]
#[ignore = "needs a Node checkout in NODE_TEST_DIR"]
fn node_buffer_suite() {
    let Ok(dir) = std::env::var("NODE_TEST_DIR") else {
        return;
    };
    let filter = std::env::var("NODE_TEST_FILTER").unwrap_or_default();
    let mut files: Vec<_> = std::fs::read_dir(std::path::Path::new(&dir).join("parallel"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            name.ends_with(".js")
                && [
                    "test-buffer-",
                    "test-string-decoder",
                    "test-whatwg-encoding-custom-",
                    "test-btoa-atob",
                ]
                .iter()
                .any(|prefix| name.starts_with(prefix))
                && name.contains(&filter)
        })
        .collect();
    files.sort();
    let (mut passed, mut skipped, mut failed) = (0, 0, 0);
    for path in files {
        let source = std::fs::read_to_string(&path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        // Tests run with node flags (`// Flags: --expose-internals`) need
        // internals a user realm does not have.
        if source
            .lines()
            .take(5)
            .any(|line| line.starts_with("// Flags:"))
        {
            println!("SKIP {name}: node flags");
            skipped += 1;
            continue;
        }
        match run_node_test(&source) {
            Ok(outcome) if outcome == "ok" => {
                println!("PASS {name}");
                passed += 1;
            }
            Ok(outcome) => {
                println!("SKIP {name}: {outcome}");
                skipped += 1;
            }
            Err(error) => {
                println!(
                    "FAIL {name}: {}",
                    error.lines().take(6).collect::<Vec<_>>().join("\n    ")
                );
                failed += 1;
            }
        }
    }
    println!("{passed} passed, {failed} failed, {skipped} skipped");
}

#[test]
fn buffer_round_trips_every_encoding() {
    assert_eq!(
        eval(
            "const { Buffer } = require('buffer');
             const s = 'héllo wörld 😀';
             return ['utf8', 'utf16le', 'latin1', 'ascii', 'hex', 'base64', 'base64url']
               .map((e) => e + ':' + Buffer.from(s, e).toString(e === 'hex' || e.startsWith('base64') ? e : 'hex'))
               .join(' ');"
        )
        .unwrap(),
        "utf8:68c3a96c6c6f2077c3b6726c6420f09f9880 \
         utf16le:6800e9006c006c006f0020007700f60072006c00640020003dd800de \
         latin1:68e96c6c6f2077f6726c64203d00 ascii:68e96c6c6f2077f6726c64203d00 hex: \
         base64:hllowrld base64url:hllowrld"
    );
}
