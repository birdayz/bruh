use super::*;

/// Boot a realm in a fresh runtime and evaluate `script` (a function body
/// returning a string) in it.
pub(crate) fn eval(script: &str) -> Result<String, String> {
    let rt = rquickjs::Runtime::new().unwrap();
    rt.set_memory_limit(256 << 20);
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
        boot(&ctx).map_err(shown)?;
        let value: String = ctx
            .eval(format!("(() => {{ {script} }})()"))
            .map_err(shown)?;
        while ctx.execute_pending_job() {}
        Ok(value)
    })
}

/// Which public modules load, and which binding properties the library asked
/// for and did not get: `cargo test -p bruh-script probe -- --ignored --nocapture`.
#[test]
#[ignore = "development probe"]
fn probe() {
    let modules = std::env::var("PROBE").unwrap_or_else(|_| {
        "path events util buffer string_decoder stream assert url fs os readline child_process timers".into()
    });
    let list = modules
        .split_whitespace()
        .map(|m| format!("'{m}'"))
        .collect::<Vec<_>>()
        .join(",");
    let report = eval(&format!(
        "const out = []; for (const m of [{list}]) {{ try {{ require(m); out.push(m + ': ok'); }} catch (e) {{ out.push(m + ': ' + e.message + '\\n    ' + String(e.stack).split('\\n').slice(0, 4).join('\\n    ')); }} }} out.push('missing: ' + globalThis[Symbol.for('bruh.node.missing')]().join(' ')); return out.join('\\n');"
    ));
    println!("{}", report.unwrap_or_else(|e| e));
}

#[test]
#[ignore = "development probe"]
fn probe_eval() {
    let script = std::env::var("PROBE_EVAL").unwrap_or_else(|_| "return typeof require".into());
    println!("{}", eval(&script).unwrap_or_else(|e| e));
}

#[test]
#[ignore = "measurement"]
fn boot_cost() {
    // The first boot compiles; later ones read the process's bytecode.
    for run in ["cold", "warm"] {
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        let before = rt.memory_usage().malloc_size;
        let started = std::time::Instant::now();
        ctx.with(|ctx| {
            boot(&ctx).unwrap();
        });
        let elapsed = started.elapsed();
        rt.run_gc();
        let after = rt.memory_usage().malloc_size;
        println!("boot ({run}): {elapsed:?}, {} KiB", (after - before) / 1024);
    }
}

#[test]
fn public_ids_follow_nodes_scheme_rules() {
    assert_eq!(public_id("node:fs/promises"), Some("fs/promises"));
    assert_eq!(public_id("path"), Some("path"));
    assert_eq!(public_id("internal/util"), None);
    assert_eq!(public_id("node:internal/util"), None);
    assert_eq!(public_id("test"), None);
    assert_eq!(public_id("node:test"), Some("test"));
    assert_eq!(public_id("left-pad"), None);
}

#[test]
fn nodes_path_module_runs_unmodified() {
    assert_eq!(
        eval("const path = require('node:path'); return [path.join('a', '..', 'b', 'c.txt'), path.extname('x.tar.gz'), path.relative('/a/b', '/a/c/d')].join(' ')").unwrap(),
        "b/c.txt .gz ../c/d"
    );
}

#[tokio::test]
async fn timers_immediates_and_ticks_run_in_nodes_order() {
    let host: std::sync::Arc<dyn crate::Host> = std::sync::Arc::new(NoTools);
    let execution = crate::execute(
        "const order: string[] = []; \
         setTimeout(() => order.push('timeout 200'), 200); \
         setTimeout(() => order.push('timeout 0'), 0); \
         setImmediate(() => order.push('immediate')); \
         process.nextTick(() => order.push('tick')); \
         Promise.resolve().then(() => order.push('microtask')); \
         const interval = setInterval(() => { order.push('interval'); if (order.filter(x => x === 'interval').length === 2) clearInterval(interval); }, 40); \
         await new Promise(resolve => setTimeout(resolve, 400)); \
         return order;",
        host,
        crate::Limits::default(),
    )
    .await
    .unwrap();
    // What node v26 prints for the same ES module, except that a 0 ms
    // timeout and an immediate race in Node too (the timer fires first
    // when a millisecond has passed when the loop starts).
    let order: Vec<String> = serde_json::from_value(execution.value).unwrap();
    let mut first = order[2..4].to_vec();
    first.sort();
    assert_eq!(&order[..2], ["microtask", "tick"], "{order:?}");
    assert_eq!(first, ["immediate", "timeout 0"], "{order:?}");
    // The interval is long enough that a stalled start does not let it fire
    // before the first loop turn's immediate (timers run before immediates);
    // under load it may still fire late: that it repeats and clears is the point.
    let mut rest = order[4..].to_vec();
    rest.sort();
    assert_eq!(rest, ["interval", "interval", "timeout 200"], "{order:?}");
}

#[tokio::test]
async fn uncaught_errors_and_rejections_take_nodes_path() {
    let run = |source: &'static str| {
        let host: std::sync::Arc<dyn crate::Host> = std::sync::Arc::new(NoTools);
        crate::execute(source, host, crate::Limits::default())
    };
    // Nothing listens: the script fails with the error, after 'exit' (1).
    let error = run(
        "process.on('exit', (c) => console.log('exit', c)); Promise.reject(new Error('nobody'));",
    )
    .await
    .unwrap_err();
    assert!(error.0.contains("Error: nobody"), "{}", error.0);
    let error = run("setTimeout(() => { throw new TypeError('in a timer'); }, 1);")
        .await
        .unwrap_err();
    assert!(error.0.contains("TypeError: in a timer"), "{}", error.0);
    let error = run("throw 'a string';").await.unwrap_err();
    assert!(error.0.contains("Uncaught 'a string'"), "{}", error.0);
    // A listener handles them and the script goes on.
    let execution = run(
        "process.on('uncaughtException', (e, origin) => console.log('caught', e.message, origin)); \
         process.on('unhandledRejection', (r) => console.log('unhandled', r.message)); \
         Promise.reject(new Error('r')); setTimeout(() => console.log('timer ran'), 5); throw new Error('top');",
    )
    .await
    .unwrap();
    assert_eq!(
        execution.logs,
        ["caught top unhandledRejection", "unhandled r", "timer ran"]
    );
}

#[tokio::test]
async fn a_pending_timer_keeps_the_script_running_and_an_unref_one_does_not() {
    let host: std::sync::Arc<dyn crate::Host> = std::sync::Arc::new(NoTools);
    let started = std::time::Instant::now();
    let execution = crate::execute(
        "globalThis.fired = false; setTimeout(() => console.log('fired'), 100); setTimeout(() => console.log('never'), 60_000).unref(); return 'returned';",
        host,
        crate::Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(execution.logs, ["fired"]);
    assert_eq!(execution.value, serde_json::json!("returned"));
    assert!(started.elapsed() >= std::time::Duration::from_millis(100));
    // Far below the unref'd timer, far above what a loaded machine takes.
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
}

struct NoTools;
#[async_trait::async_trait]
impl crate::Host for NoTools {
    fn operations(&self) -> Vec<crate::Operation> {
        Vec::new()
    }
    async fn call(&self, name: &str, _: serde_json::Value) -> Result<serde_json::Value, String> {
        Err(format!("no tool {name}"))
    }
}

#[test]
fn user_require_refuses_internal_and_unknown_modules() {
    assert_eq!(
        eval("const codes = []; for (const id of ['internal/util', 'node:nope', 'nope', 'test']) { try { require(id); codes.push('loaded'); } catch (e) { codes.push(e.code); } } return codes.join(' ')").unwrap(),
        "MODULE_NOT_FOUND ERR_UNKNOWN_BUILTIN_MODULE MODULE_NOT_FOUND MODULE_NOT_FOUND"
    );
}
