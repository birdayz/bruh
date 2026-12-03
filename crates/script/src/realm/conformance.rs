//! Node's own test suite against the realm (RFC 0024): every file vendored in
//! `node/test/parallel` runs as `node file` would, in its own process, and its
//! outcome is compared with `node/expectations.txt`. Run it with
//! `just node-test-suite`; it is an ignored test because a full run takes
//! minutes.
//!
//! `node_conformance` is the driver. For each file it starts this test binary
//! again, running only `worker` with the file in `NODE_CONFORMANCE_FILE`, so a
//! crash, an abort or a hang in one file costs that file and nothing else.
//! The worker boots a realm, loads the file with `conformance.js` (a CommonJS
//! loader for files on disk plus the end of Node's run: uncaught errors,
//! unhandled rejections, process 'exit') or as an ES module, drains the job
//! queue and prints one result line.
use super::{boot, module_source, public_id};
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{Ctx, Function, Module, Object, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A test that takes longer has hung; Node's own runner allows 120 s on slow
/// machines, but no test in scope needs more than a few seconds in Node.
const TIMEOUT: Duration = Duration::from_secs(30);
const MARKER: &str = "NODE_CONFORMANCE_RESULT ";
/// Flags that change nothing the harness observes (it does not check stderr).
const HARMLESS_FLAGS: &[&str] = &["--no-warnings"];

fn node_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("node")
}

fn expectations_path() -> PathBuf {
    node_dir().join("expectations.txt")
}

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Pass,
    Fail(String),
    /// Not run: outside RFC 0024's modules (a node flag, an internal binding).
    Skip(String),
}

impl Outcome {
    fn word(&self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Fail(_) => "fail",
            Outcome::Skip(_) => "skip",
        }
    }

    fn line(&self, name: &str) -> String {
        match self {
            Outcome::Pass => format!("{name} pass"),
            Outcome::Fail(reason) | Outcome::Skip(reason) => {
                format!("{name} {} {reason}", self.word())
            }
        }
    }

    fn parse(text: &str) -> Option<Outcome> {
        let (word, reason) = text.split_once(' ').unwrap_or((text, ""));
        let reason = reason.trim().to_owned();
        match word {
            "pass" => Some(Outcome::Pass),
            "fail" => Some(Outcome::Fail(reason)),
            "skip" => Some(Outcome::Skip(reason)),
            _ => None,
        }
    }
}

/// One line, short enough to read in a list. Paths inside the checkout are
/// written relative to it, so the recorded file does not depend on where it is.
fn reason(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let line = line.replace(concat!(env!("CARGO_MANIFEST_DIR"), "/"), "crates/script/");
    let mut out: String = line.chars().take(200).collect();
    if out.is_empty() {
        out.push_str("(no message)");
    }
    out
}

/// `name -> outcome`, from lines `name pass` / `name fail reason` /
/// `name skip reason`; `#` starts a comment line.
fn read_expectations(text: &str) -> BTreeMap<String, Outcome> {
    let mut out = BTreeMap::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, rest) = line.split_once(' ').unwrap_or((line, ""));
        let outcome = Outcome::parse(rest.trim()).unwrap_or_else(|| {
            panic!(
                "expectations.txt:{}: expected pass, fail or skip: {line}",
                number + 1
            )
        });
        out.insert(name.to_owned(), outcome);
    }
    out
}

/// The `// Flags:` line Node's runner (tools/test.py) passes to node.
fn flags(source: &str) -> Vec<String> {
    source
        .lines()
        .take(40)
        .find_map(|line| line.strip_prefix("// Flags:"))
        .map(|flags| flags.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Why a file cannot run here regardless of the runtime, if it cannot.
fn excluded(source: &str) -> Option<String> {
    let unsupported: Vec<_> = flags(source)
        .into_iter()
        .filter(|flag| !HARMLESS_FLAGS.contains(&flag.as_str()))
        .collect();
    (!unsupported.is_empty()).then(|| format!("node flags: {}", unsupported.join(" ")))
}

fn test_files(filter: &str) -> Vec<PathBuf> {
    let dir = node_dir().join("test/parallel");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}; run `just vendor-node`", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with("test-")
                && [".js", ".mjs", ".cjs"]
                    .iter()
                    .any(|ext| name.ends_with(ext))
                && name.contains(filter)
        })
        .collect();
    files.sort();
    files
}

/// Run one file in a child process: this binary, running only `worker`.
fn run_isolated(file: &Path, slot: usize, tmp: &Path) -> Outcome {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "realm::conformance::worker",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
            "-q",
        ])
        .env("NODE_CONFORMANCE_FILE", file)
        // What test/common reads: no flag re-spawn (the driver handles
        // flags), and a scratch tmpdir outside the source tree.
        .env("NODE_SKIP_FLAG_CHECK", "1")
        .env("NODE_TEST_DIR", tmp)
        .env("TEST_THREAD_ID", slot.to_string())
        .current_dir(node_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the conformance worker");
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    // The worker interrupts itself at TIMEOUT; this catches native hangs.
    let deadline = Instant::now() + TIMEOUT + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let output = reader.join().unwrap_or_default();
    if let Some(line) = output.lines().find_map(|line| line.strip_prefix(MARKER)) {
        return Outcome::parse(line).unwrap_or_else(|| Outcome::Fail(reason(line)));
    }
    match status {
        None => Outcome::Fail("harness: killed after the deadline".into()),
        Some(status) => {
            use std::os::unix::process::ExitStatusExt;
            match status.signal() {
                Some(signal) => Outcome::Fail(format!("harness: crashed with signal {signal}")),
                None => Outcome::Fail(format!(
                    "harness: worker exited with {status} and no result"
                )),
            }
        }
    }
}

/// The driver: `just node-test-suite [filter]`, or
/// `just node-test-suite-update [filter]` to record the outcomes.
#[test]
#[ignore = "runs Node's test suite; use `just node-test-suite`"]
fn node_conformance() {
    let filter = std::env::var("NODE_CONFORMANCE_FILTER").unwrap_or_default();
    let update = std::env::var("NODE_CONFORMANCE_UPDATE").is_ok_and(|v| !v.is_empty() && v != "0");
    let expected_text = std::fs::read_to_string(expectations_path()).unwrap_or_default();
    let expected = read_expectations(&expected_text);
    let files = test_files(&filter);
    let tmp = tempfile::tempdir().unwrap();

    let jobs: Vec<(String, PathBuf)> = files
        .iter()
        .map(|path| {
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                path.clone(),
            )
        })
        .collect();
    let results = Arc::new(Mutex::new(BTreeMap::new()));
    let next = Arc::new(AtomicUsize::new(0));
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let started = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((name, path)) = jobs.get(index) else {
                        break;
                    };
                    let source = std::fs::read_to_string(path).unwrap_or_default();
                    let outcome = match (expected.get(name), excluded(&source)) {
                        // A skip in the file is a decision someone wrote down.
                        (Some(Outcome::Skip(why)), _) => Outcome::Skip(why.clone()),
                        (_, Some(why)) => Outcome::Skip(why),
                        _ => run_isolated(path, index, tmp.path()),
                    };
                    results.lock().unwrap().insert(name.clone(), outcome);
                }
            });
        }
    });
    let results = Arc::try_unwrap(results).unwrap().into_inner().unwrap();

    let count = |word: &str| results.values().filter(|o| o.word() == word).count();
    eprintln!(
        "node conformance: {} files in {:.0?}: {} pass, {} fail, {} skip",
        results.len(),
        started.elapsed(),
        count("pass"),
        count("fail"),
        count("skip")
    );

    if update {
        // Entries outside this run's filter are kept as they were.
        let mut merged = expected.clone();
        merged.extend(results.clone());
        let mut text = String::from(EXPECTATIONS_HEADER);
        for (name, outcome) in &merged {
            text.push_str(&outcome.line(name));
            text.push('\n');
        }
        std::fs::write(expectations_path(), text).unwrap();
        eprintln!("wrote {}", expectations_path().display());
        return;
    }

    let mut problems = Vec::new();
    for (name, outcome) in &results {
        match (expected.get(name), outcome) {
            (None, _) => problems.push(format!(
                "{name}: no expectation; now {}",
                outcome.line(name)
            )),
            (Some(Outcome::Pass), Outcome::Fail(why)) => {
                problems.push(format!("{name}: REGRESSION: {why}"))
            }
            (Some(Outcome::Fail(_)), Outcome::Pass) => problems.push(format!(
                "{name}: unexpected pass; record it with `just node-test-suite-update`"
            )),
            (Some(Outcome::Pass | Outcome::Fail(_)), Outcome::Skip(why)) => {
                problems.push(format!("{name}: expected to run, but excluded: {why}"))
            }
            _ => {}
        }
    }
    if filter.is_empty() {
        for name in expected.keys().filter(|name| !results.contains_key(*name)) {
            problems.push(format!("{name}: in expectations.txt but not vendored"));
        }
    }
    assert!(
        problems.is_empty(),
        "{} differences from node/expectations.txt:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

const EXPECTATIONS_HEADER: &str = "\
# Node's own tests (crates/script/node/test/parallel) against the script
# runtime, one line per file: `name pass`, `name fail <first error>` or
# `name skip <why it is excluded>`. Generated by `just
# node-test-suite-update`; skip lines are kept across updates. See the
# crate README.
";

/// The worker: runs `NODE_CONFORMANCE_FILE`, prints one result line and exits
/// without tearing the runtime down (a leaked value would trip QuickJS's
/// exit-time assertions and turn a pass into a crash).
#[test]
#[ignore = "started by node_conformance"]
fn worker() {
    let Some(file) = std::env::var_os("NODE_CONFORMANCE_FILE") else {
        return;
    };
    let file = PathBuf::from(file);
    let outcome = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || run_file(&file, TIMEOUT))
        .unwrap()
        .join()
        .unwrap_or_else(|panic| {
            let text = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_default();
            Outcome::Fail(format!("harness: panic: {}", reason(&text)))
        });
    let line = match &outcome {
        Outcome::Pass => "pass".to_owned(),
        Outcome::Fail(why) | Outcome::Skip(why) => format!("{} {}", outcome.word(), reason(why)),
    };
    // Paths relative to node/, so expectations do not name this checkout.
    let line = line.replace(&format!("{}/", node_dir().display()), "");
    println!("{MARKER}{line}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    std::process::exit(0);
}

/// Lexically normalize `path` (no filesystem access).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Module names: `node:<id>` for built-ins, `conformance:module` for the
/// harness's `module`, absolute paths for files.
struct TestResolver;
impl Resolver for TestResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        if name == "module" || name == "node:module" {
            return Ok("conformance:module".into());
        }
        if let Some(id) = public_id(name) {
            return Ok(format!("node:{id}"));
        }
        let path = name.strip_prefix("file://").unwrap_or(name);
        if path.starts_with("./") || path.starts_with("../") || path.starts_with('/') {
            let base = Path::new(base).parent().unwrap_or(Path::new("/"));
            return Ok(normalize(&base.join(path)).to_string_lossy().into_owned());
        }
        Err(rquickjs::Error::new_resolving(base, name))
    }
}

/// Built-ins as `realm::module_source` exposes them; `.mjs` files as ES
/// modules with Node's `import.meta`; other files through the CommonJS
/// loader, its exports as default and named exports.
struct TestLoader;
impl Loader for TestLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, rquickjs::module::Declared>> {
        let harness = "globalThis.__nodeConformance";
        let source = if name == "conformance:module" {
            format!(
                "const m = {harness}.module; export default m; export const createRequire = m.createRequire, builtinModules = m.builtinModules, isBuiltin = m.isBuiltin;"
            )
        } else if let Some(id) = name.strip_prefix("node:") {
            module_source(ctx, id)?
        } else if name.ends_with(".mjs") {
            let source = std::fs::read_to_string(name)
                .map_err(|e| rquickjs::Error::new_loading_message(name, e.to_string()))?;
            let register: Function =
                ctx.eval("globalThis[Symbol.for('bruh.node.registerSource')]")?;
            register.call::<_, ()>((name, source.as_str()))?;
            let module = Module::declare(ctx.clone(), name, source)?;
            let meta = module.meta()?;
            meta.set("url", format!("file://{name}"))?;
            meta.set("filename", name)?;
            meta.set(
                "dirname",
                Path::new(name)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned()),
            )?;
            return Ok(module);
        } else {
            let harness_object: Object = ctx.globals().get("__nodeConformance")?;
            let require_file: Function = harness_object.get("requireFile")?;
            let exports: Value = require_file.call((name,))?;
            let mut module =
                format!("const m = {harness}.requireFile({name:?});\nexport default m;\n");
            if let Some(object) = exports.as_object() {
                for key in object.keys::<String>() {
                    let key = key?;
                    if key != "default" && crate::aliases::identifier(&key) {
                        module.push_str(&format!("export const {key} = m.{key};\n"));
                    }
                }
            }
            module
        };
        Module::declare(ctx.clone(), name, source)
    }
}

/// Render a caught exception as one line.
fn caught<'js>(ctx: &Ctx<'js>, harness: &Object<'js>, error: rquickjs::Error) -> String {
    let value = match error {
        rquickjs::Error::Exception => ctx.catch(),
        other => return other.to_string(),
    };
    describe(harness, value)
}

fn describe<'js>(harness: &Object<'js>, value: Value<'js>) -> String {
    harness
        .get::<_, Function>("describe")
        .and_then(|describe| describe.call::<_, String>((value,)))
        .unwrap_or_else(|_| "unprintable exception".into())
}

/// An uncaught error's stack text as one line: its first line and its
/// first frame, as `describe` shows a caught one.
fn fatal_line(text: &str) -> String {
    if std::env::var_os("NODE_CONFORMANCE_VERBOSE").is_some() {
        eprintln!("{text}");
    }
    let first = text.lines().next().unwrap_or("");
    match text
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("at "))
    {
        Some(frame) => reason(&format!("{first} ({frame})")),
        None => reason(first),
    }
}

/// The realm's rejection tracker, installed once the realm booted.
type Rejections = Rc<RefCell<Option<super::RejectionTracker>>>;

/// Boot a realm, run `file` as Node runs a main module, and report.
fn run_file(file: &Path, timeout: Duration) -> Outcome {
    let rt = rquickjs::Runtime::new().unwrap();
    rt.set_memory_limit(1 << 30);
    rt.set_max_stack_size(4 << 20);
    let started = Instant::now();
    let timed_out = Arc::new(AtomicBool::new(false));
    let flag = timed_out.clone();
    rt.set_interrupt_handler(Some(Box::new(move || {
        let late = started.elapsed() >= timeout;
        if late {
            flag.store(true, Ordering::Relaxed);
        }
        late
    })));
    let rejections: Rejections = Rc::default();
    let tracked = rejections.clone();
    rt.set_host_promise_rejection_tracker(Some(Box::new(move |ctx, promise, reason, handled| {
        if let Some(track) = tracked.borrow().as_ref() {
            track(ctx, promise, reason, handled);
        }
    })));
    rt.set_loader(TestResolver, TestLoader);
    let context = rquickjs::Context::full(&rt).unwrap();
    let filename = file.to_string_lossy().into_owned();
    let outcome =
        context.with(|ctx| run_in(ctx, &filename, &rejections, &timed_out, started + timeout));
    // Undelivered rejections hold values; the runtime is leaked anyway.
    std::mem::forget(rejections);
    let outcome = if timed_out.load(Ordering::Relaxed) {
        Outcome::Fail(format!("timeout after {timeout:?}"))
    } else {
        outcome
    };
    // Leak rather than tear down: see `worker`.
    std::mem::forget(context);
    std::mem::forget(rt);
    outcome
}

fn run_in<'js>(
    ctx: Ctx<'js>,
    filename: &str,
    rejections: &Rejections,
    timed_out: &AtomicBool,
    deadline: Instant,
) -> Outcome {
    let thrown = |error: rquickjs::Error| match ctx.catch().as_exception() {
        Some(e) => format!(
            "{}: {}",
            e.message().unwrap_or_default(),
            e.stack().unwrap_or_default().trim()
        ),
        None => error.to_string(),
    };
    let (fs_answers, fs_watches) = match install_fs(&ctx) {
        Ok(answers) => answers,
        Err(error) => {
            return Outcome::Fail(format!(
                "harness: fs install failed: {}",
                reason(&thrown(error))
            ));
        }
    };
    let children = match super::conformance_child::install(&ctx) {
        Ok(children) => children,
        Err(error) => {
            return Outcome::Fail(format!(
                "harness: child install failed: {}",
                reason(&thrown(error))
            ));
        }
    };
    let event_loop = match boot(&ctx) {
        Ok(event_loop) => event_loop,
        Err(error) => {
            return Outcome::Fail(format!(
                "harness: realm boot failed: {}",
                reason(&thrown(error))
            ));
        }
    };
    if std::env::var_os("NODE_CONFORMANCE_VERBOSE").is_some() {
        event_loop.set_output(|line| eprintln!("{line}"));
    }
    *rejections.borrow_mut() = Some(event_loop.rejection_tracker());
    let harness = match install(&ctx) {
        Ok(harness) => harness,
        Err(error) => {
            return Outcome::Fail(format!(
                "harness: install failed: {}",
                reason(&thrown(error))
            ));
        }
    };
    let call = |name: &str, arg: Value<'js>| -> rquickjs::Result<Value<'js>> {
        harness.get::<_, Function<'js>>(name)?.call((arg,))
    };
    let name = || rquickjs::String::from_str(ctx.clone(), filename).map(|s| s.into_value());
    let _ = name().and_then(|n| call("prepare", n));

    // Uncaught: handed to 'uncaughtException' listeners, else the end.
    let uncaught = |value: Value<'js>| -> Result<(), String> {
        // An uncaught exception already reported (natives.fatal) ends the run.
        if let Some(text) = event_loop.fatal() {
            return Err(fatal_line(&text));
        }
        // process.exit unwinds as an uncatchable error; the loop ends it.
        if event_loop.exit_code().is_some() {
            return Ok(());
        }
        let handled = call("uncaught", value.clone())
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if event_loop.exit_code().is_some() {
            let _ = ctx.catch();
            return Ok(());
        }
        if handled {
            Ok(())
        } else {
            Err(describe(&harness, value))
        }
    };
    let main = if filename.ends_with(".mjs") {
        Module::import(&ctx, filename)
            .and_then(|main| event_loop.watch_main(&main).map(|()| Some(main)))
    } else {
        name().and_then(|n| call("runMain", n)).map(|_| None)
    };
    let main = match main {
        Ok(main) => main,
        Err(rquickjs::Error::Exception) => {
            if let Err(text) = uncaught(ctx.catch()) {
                return Outcome::Fail(text);
            }
            None
        }
        Err(error) => return Outcome::Fail(format!("harness: {error}")),
    };

    // An error thrown out of loop work (a timer, a tick) is uncaught.
    let checked = |result: rquickjs::Result<bool>| -> Result<bool, Outcome> {
        match result {
            Ok(ran) => Ok(ran),
            Err(rquickjs::Error::Exception) => {
                uncaught(ctx.catch()).map(|()| true).map_err(Outcome::Fail)
            }
            Err(error) => Err(Outcome::Fail(format!("harness: {error}"))),
        }
    };
    let mut main_settled = false;
    // A child request's answer or a child's event, as the interpreter
    // delivers it.
    let deliver = |message: super::conformance_child::Message| -> rquickjs::Result<bool> {
        use super::conformance_child::Message;
        match message {
            Message::Answer(id, ok, meta) => {
                event_loop.complete(id, ok, meta, Value::new_undefined(ctx.clone()))?
            }
            Message::Event(handle, event) => {
                if matches!(event, bruh_core::process_run::Event::Exit { .. }) {
                    children.exited(handle);
                }
                let (kind, meta, bytes) = crate::child::event(event);
                let bytes = match bytes {
                    Some(bytes) => {
                        rquickjs::ArrayBuffer::new_copy(ctx.clone(), bytes)?.into_value()
                    }
                    None => Value::new_undefined(ctx.clone()),
                };
                event_loop.event(handle, kind, meta, bytes)?;
            }
        }
        Ok(true)
    };

    // Node's loop (src/api/embed_helpers.cc SpinEventLoop): microtasks and
    // ticks, unhandled rejections, then timers and immediates while the loop
    // is alive; once it is not, 'beforeExit', which may schedule more.
    // An ES module evaluates inside a microtask checkpoint, so its
    // microtasks run before its ticks; after a CommonJS main, ticks first.
    if main.is_some() {
        while event_loop.exit_code().is_none() && ctx.execute_pending_job() {}
    }
    loop {
        if let Some(text) = event_loop.fatal() {
            return Outcome::Fail(fatal_line(&text));
        }
        // process.exit(code): 'exit' was emitted; nothing more runs.
        if let Some(code) = event_loop.exit_code() {
            return if code == 0 {
                Outcome::Pass
            } else {
                Outcome::Fail(format!("exit code {code}"))
            };
        }
        // As after any callback: the nextTick queue, then microtasks.
        if let Err(outcome) = checked(event_loop.after_callback()) {
            return outcome;
        }
        // A watch's next event, as the interpreter delivers host events.
        let event = fs_watches
            .borrow_mut()
            .iter_mut()
            .find_map(|(handle, watch)| watch.events.try_recv().ok().map(|event| (*handle, event)));
        if let Some((handle, event)) = event {
            let delivered = event_loop
                .event(
                    handle,
                    "change",
                    crate::fs::watch_event(&event),
                    Value::new_undefined(ctx.clone()),
                )
                .map(|()| true);
            if let Err(outcome) = checked(delivered) {
                return outcome;
            }
            continue;
        }
        // Poll phase: deliver the filesystem requests that were already queued
        // before this turn, then run due timers and immediates (libuv's check
        // phase) before delivering requests queued by their callbacks.
        let batch = fs_answers.borrow().len();
        if batch > 0 {
            if event_loop
                .timeout()
                .is_some_and(|w| w <= Duration::from_millis(2))
            {
                std::thread::sleep(Duration::from_micros(300));
            }
            for _ in 0..batch {
                let Some((id, result)) = fs_answers.borrow_mut().pop_front() else {
                    break;
                };
                let (ok, meta, bytes) = crate::fs::encode(result);
                let bytes = match bytes {
                    Some(bytes) => {
                        rquickjs::ArrayBuffer::new_copy(ctx.clone(), bytes).map(|b| b.into_value())
                    }
                    None => Ok(Value::new_undefined(ctx.clone())),
                };
                let delivered = bytes
                    .and_then(|bytes| event_loop.complete(id, ok, meta, bytes))
                    .map(|()| true);
                if let Err(outcome) = checked(delivered) {
                    return outcome;
                }
                if let Err(outcome) = checked(event_loop.after_callback()) {
                    return outcome;
                }
                while event_loop.exit_code().is_none() && ctx.execute_pending_job() {}
                if event_loop.fatal().is_some() || event_loop.exit_code().is_some() {
                    break;
                }
            }
            if event_loop.fatal().is_none()
                && event_loop.exit_code().is_none()
                && event_loop.timeout() == Some(Duration::ZERO)
                && let Err(outcome) = checked(event_loop.turn())
            {
                return outcome;
            }
            continue;
        }
        if let Some(message) = children.next(Duration::ZERO) {
            if let Err(outcome) = checked(deliver(message)) {
                return outcome;
            }
            continue;
        }
        if ctx.execute_pending_job() {
            while event_loop.exit_code().is_none() && ctx.execute_pending_job() {}
            continue;
        }
        if timed_out.load(Ordering::Relaxed) {
            return Outcome::Fail("timeout".into());
        }
        // An ES module's error rejects its import promise, which Node's
        // rejection handling reports (the tracker saw it).
        if let Some(main) = main.as_ref().filter(|_| !main_settled)
            && let Some(result) = main.result::<Value>()
        {
            main_settled = true;
            if result.is_err() {
                ctx.catch();
            }
            continue;
        }
        {
            // uv_loop_alive: an unreferenced immediate or timer does not run
            // once nothing else keeps the loop going.
            if event_loop.alive() {
                let left = deadline.saturating_duration_since(Instant::now());
                match event_loop.timeout() {
                    Some(wait)
                        if wait > left
                            && fs_watches.borrow().is_empty()
                            && !event_loop.has_handles() =>
                    {
                        return Outcome::Fail("timeout".into());
                    }
                    // Children's messages end the wait early.
                    wait => {
                        // Watches are polled: wait briefly for their events.
                        let cap = if fs_watches.borrow().is_empty() {
                            50
                        } else {
                            1
                        };
                        let wait = wait.unwrap_or(left).min(Duration::from_millis(cap));
                        if let Some(message) = children.next(wait) {
                            if let Err(outcome) = checked(deliver(message)) {
                                return outcome;
                            }
                            continue;
                        }
                    }
                }
                if let Err(outcome) = checked(event_loop.turn()) {
                    return outcome;
                }
                continue;
            }
            if let Err(outcome) =
                checked(call("beforeExit", Value::new_undefined(ctx.clone())).map(|_| false))
            {
                return outcome;
            }
            // What the listeners queued runs as part of the emit; only a
            // live loop brings another round (SpinEventLoop).
            loop {
                let jobs = ctx.execute_pending_job();
                match checked(event_loop.after_callback()) {
                    Ok(ticks) if jobs || ticks => continue,
                    Ok(_) => break,
                    Err(outcome) => return outcome,
                }
            }
            if event_loop.alive() || event_loop.fatal().is_some() {
                continue;
            }
            break;
        }
    }
    match call("exit", Value::new_undefined(ctx.clone())) {
        Ok(code) => match code.as_number().map(|n| n as i64).unwrap_or(0) {
            0 => Outcome::Pass,
            code => Outcome::Fail(format!("exit code {code}")),
        },
        Err(rquickjs::Error::Exception) => match event_loop.exit_code() {
            Some(0) => Outcome::Pass,
            Some(code) => Outcome::Fail(format!("exit code {code}")),
            None => Outcome::Fail(format!(
                "in 'exit': {}",
                caught(&ctx, &harness, rquickjs::Error::Exception)
            )),
        },
        Err(error) => Outcome::Fail(format!("harness: {error}")),
    }
}

type FsAnswers = Rc<RefCell<std::collections::VecDeque<(u32, FsResult)>>>;
type FsWatches = Rc<RefCell<BTreeMap<u32, bruh_core::fs_op::Watch>>>;
type FsResult = Result<bruh_core::fs_op::Response, bruh_core::fs_op::Error>;

/// The natives a host with this computer's filesystem gives the realm, as
/// `install_node` in lib.rs does: every operation runs locally, relative to
/// the process's working directory, and an asynchronous one is answered on
/// the next loop iteration.
fn install_fs<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<(FsAnswers, FsWatches)> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let files = bruh_core::fs_op::Files::default();
    let answers: FsAnswers = Rc::default();
    let watches: FsWatches = Rc::default();
    let parse = |ctx: &Ctx<'js>,
                 request: &str,
                 data: &Value<'js>|
     -> rquickjs::Result<bruh_core::fs_op::Request> {
        let data = if data.is_undefined() || data.is_null() {
            None
        } else {
            let array = rquickjs::TypedArray::<u8>::from_value(data.clone())?;
            Some(unsafe { array.as_bytes() }.unwrap_or_default().to_vec())
        };
        crate::fs::parse(request, data, crate::Limits::default().heap_bytes)
            .map_err(|e| rquickjs::Exception::throw_message(ctx, &e))
    };
    let globals = ctx.globals();
    globals.set("__cwd", cwd.to_string_lossy().into_owned())?;
    let (sync_cwd, sync_files) = (cwd.clone(), files.clone());
    globals.set(
        "__fsSync",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, request: String, data: rquickjs::function::Opt<Value<'js>>| -> rquickjs::Result<rquickjs::convert::List<(bool, String, Value<'js>)>> {
                let data = data.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
                let request = parse(&ctx, &request, &data)?;
                let (ok, meta, bytes) = crate::fs::encode(bruh_core::fs_op::run_local(request, &sync_cwd, &sync_files));
                let bytes = match bytes {
                    Some(bytes) => rquickjs::ArrayBuffer::new_copy(ctx.clone(), bytes)?.into_value(),
                    None => Value::new_undefined(ctx.clone()),
                };
                Ok(rquickjs::convert::List((ok, meta, bytes)))
            },
        )?,
    )?;
    let watching = watches.clone();
    let watch_cwd = cwd.clone();
    let next_watch = std::cell::Cell::new(1u32 << 30);
    globals.set(
        "__watchSync",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  request: String|
                  -> rquickjs::Result<rquickjs::convert::List<(bool, String)>> {
                let op = crate::fs::parse_watch(&request)
                    .map_err(|e| rquickjs::Exception::throw_message(&ctx, &e))?;
                Ok(rquickjs::convert::List(match op {
                    crate::fs::WatchOp::Start { path } => {
                        match bruh_core::fs_op::watch_local(&path, &watch_cwd) {
                            Ok(watch) => {
                                let handle = next_watch.get();
                                next_watch.set(handle + 1);
                                watching.borrow_mut().insert(handle, watch);
                                (true, format!("{{\"handle\":{handle}}}"))
                            }
                            Err(error) => (false, crate::fs::failure(error)),
                        }
                    }
                    crate::fs::WatchOp::Stop { handle } => {
                        watching.borrow_mut().remove(&handle);
                        (true, "{}".into())
                    }
                }))
            },
        )?,
    )?;
    let queue = answers.clone();
    let next = std::cell::Cell::new(0u32);
    globals.set(
        "__fs",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, request: String, data: Value<'js>| -> rquickjs::Result<u32> {
                let request = parse(&ctx, &request, &data)?;
                let id = next.get();
                next.set(id.wrapping_add(1));
                queue
                    .borrow_mut()
                    .push_back((id, bruh_core::fs_op::run_local(request, &cwd, &files)));
                Ok(id)
            },
        )?,
    )?;
    Ok((answers, watches))
}

/// A real `node` for tests that spawn `process.execPath` to get a child
/// (test harness only; a script's execPath stays bruh's): `NODE_CONFORMANCE_NODE`,
/// else the first `node` on PATH. Its own release need not match.
fn node_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("NODE_CONFORMANCE_NODE") {
        return Some(PathBuf::from(path));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => other,
        };
        let pinned = PathBuf::from(home).join(format!(
            ".local/share/node/node-{}-{}-{arch}/bin/node",
            super::VERSION.trim(),
            std::env::consts::OS
        ));
        if pinned.is_file() {
            return Some(pinned);
        }
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join("node"))
        .find(|path| path.is_file())
}

/// Evaluate `conformance.js` with its host functions and keep it at
/// `globalThis.__nodeConformance`, not enumerable, so common's leaked-global
/// check does not see it.
fn install<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
    let host = Object::new(ctx.clone())?;
    host.set(
        "read",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, path: String| -> rquickjs::Result<String> {
                std::fs::read_to_string(&path)
                    .map_err(|e| rquickjs::Exception::throw_message(&ctx, &format!("{path}: {e}")))
            },
        )?,
    )?;
    host.set(
        "kind",
        Function::new(ctx.clone(), |path: String| -> Option<&'static str> {
            let meta = std::fs::metadata(path).ok()?;
            Some(if meta.is_dir() { "dir" } else { "file" })
        })?,
    )?;
    host.set(
        "cwd",
        Function::new(ctx.clone(), || {
            std::env::current_dir()
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_default()
        })?,
    )?;
    host.set(
        "execPath",
        node_binary().map(|path| path.to_string_lossy().into_owned()),
    )?;
    host.set(
        "builtin",
        Function::new(ctx.clone(), |name: String| {
            public_id(&name).map(str::to_owned)
        })?,
    )?;
    host.set(
        "publicIds",
        super::BUILTINS
            .iter()
            .filter(|(id, _)| public_id(id).is_some())
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
    )?;
    // Node compiles the wrapper with compileFunction, so columns on a file's
    // first line are its own; QuickJS has no column offset, so they are
    // shifted by the wrapper's header here.
    host.set(
        "compile",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             source: String,
             filename: String,
             params: String|
             -> rquickjs::Result<Value<'js>> {
                let mut options = rquickjs::context::EvalOptions::default();
                options.global = true;
                options.strict = false;
                options.filename = Some(filename);
                ctx.eval_with_options(format!("(function ({params}) {{{source}\n}})"), options)
            },
        )?,
    )?;
    let factory: Function = ctx.eval(include_str!("conformance.js"))?;
    let harness: Object = factory.call((host,))?;
    let define: Function = ctx.eval("(value) => Object.defineProperty(globalThis, '__nodeConformance', { value, configurable: true })")?;
    define.call::<_, Value>((harness.clone(),))?;
    Ok(harness)
}

#[test]
fn expectations_parse_and_flags_exclude() {
    let parsed = read_expectations(
        "# c\ntest-a.js pass\ntest-b.js fail TypeError: x\ntest-c.js skip node flags: --expose-internals\n",
    );
    assert_eq!(parsed["test-a.js"], Outcome::Pass);
    assert_eq!(parsed["test-b.js"], Outcome::Fail("TypeError: x".into()));
    assert_eq!(parsed["test-c.js"].word(), "skip");
    assert_eq!(excluded("'use strict';\n// Flags: --no-warnings\n"), None);
    assert_eq!(
        excluded("// Flags: --expose-internals --no-warnings\n").as_deref(),
        Some("node flags: --expose-internals")
    );
}

#[test]
fn every_vendored_test_has_an_expectation() {
    let expected = read_expectations(&std::fs::read_to_string(expectations_path()).unwrap());
    let missing: Vec<_> = test_files("")
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .filter(|name| !expected.contains_key(name))
        .collect();
    assert!(
        missing.is_empty(),
        "no expectation for {missing:?}; run `just node-test-suite-update`"
    );
}

/// Run `name` from `files` in-process, as the worker does. The deadline is
/// the worker's: the realm boots inside it, and a debug-build boot can take
/// longer than any short bound on a loaded machine.
fn run_fixture(files: &[(&str, &str)], name: &str) -> Outcome {
    run_fixture_within(files, name, TIMEOUT)
}

/// As `run_fixture`, with the deadline a fixture that never finishes runs into.
fn run_fixture_within(files: &[(&str, &str)], name: &str, timeout: Duration) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    for (file, source) in files {
        std::fs::write(dir.path().join(file), source).unwrap();
    }
    let file = dir.path().join(name);
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || run_file(&file, timeout))
        .unwrap()
        .join()
        .unwrap()
}

const LIB: (&str, &str) = ("lib.js", "exports.x = 1; exports.self = __filename;");

#[test]
fn commonjs_files_require_relative_files_and_builtins() {
    let main = "const lib = require('./lib'); const path = require('node:path');\n\
        if (lib.x !== 1 || path.basename(lib.self) !== 'lib.js' || require('./lib.js') !== lib) throw new Error('bad');\n\
        if (module.id !== __filename || require.main !== module) throw new Error('module');";
    assert_eq!(
        run_fixture(&[LIB, ("main.js", main)], "main.js"),
        Outcome::Pass
    );
    match run_fixture(&[("main.js", "require('./nope')")], "main.js") {
        Outcome::Fail(why) => assert!(why.contains("MODULE_NOT_FOUND"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn es_modules_import_commonjs_builtins_and_create_require() {
    let main = "import path from 'node:path'; import { sep } from 'path'; import { x } from './lib.js';\n\
        import { createRequire } from 'module';\n\
        const require = createRequire(import.meta.url);\n\
        if (x !== 1 || require('./lib.js').x !== 1 || path.sep !== '/' || sep !== '/') throw new Error('bad');\n\
        if (!import.meta.url.endsWith('/main.mjs')) throw new Error(import.meta.url);";
    assert_eq!(
        run_fixture(&[LIB, ("main.mjs", main)], "main.mjs"),
        Outcome::Pass
    );
    match run_fixture(
        &[("main.mjs", "await 0; throw new Error('late');")],
        "main.mjs",
    ) {
        Outcome::Fail(why) => assert!(why.starts_with("Error: late"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn errors_rejections_and_hangs_fail_the_file() {
    let outcome = |source: &str| run_fixture(&[("main.js", source)], "main.js");
    match outcome("throw new TypeError('boom')") {
        Outcome::Fail(why) => assert!(why.starts_with("TypeError: boom"), "{why}"),
        other => panic!("{other:?}"),
    }
    match outcome("Promise.reject(new Error('nobody'))") {
        Outcome::Fail(why) => assert!(why.starts_with("Error: nobody"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        outcome("const p = Promise.reject(new Error('x')); p.catch(() => {});"),
        Outcome::Pass
    );
    match run_fixture_within(
        &[("main.js", "for (;;) {}")],
        "main.js",
        Duration::from_millis(500),
    ) {
        Outcome::Fail(why) => assert!(why.starts_with("timeout"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_loop_runs_timers_and_process_events_as_node() {
    let outcome = |source: &str| run_fixture(&[("main.js", source)], "main.js");
    let order = "const seen = [];\n\
        setTimeout(() => seen.push('timeout'), 5); setImmediate(() => seen.push('immediate'));\n\
        process.nextTick(() => seen.push('tick')); Promise.resolve().then(() => seen.push('micro'));\n\
        let again = true;\n\
        process.on('beforeExit', () => { seen.push('beforeExit'); if (again) { again = false; setTimeout(() => seen.push('late'), 1); } });\n\
        process.on('exit', (code) => { if (seen.join() !== 'tick,micro,immediate,timeout,beforeExit,late,beforeExit' || code !== 0) process.exitCode = 9; });";
    assert_eq!(outcome(order), Outcome::Pass);
    let esm = "const seen = []; process.nextTick(() => seen.push('tick')); Promise.resolve().then(() => seen.push('micro'));\n\
        process.on('exit', () => { if (seen.join() !== 'micro,tick') process.exitCode = 9; });";
    assert_eq!(run_fixture(&[("main.mjs", esm)], "main.mjs"), Outcome::Pass);
    assert_eq!(
        outcome("process.exitCode = 3"),
        Outcome::Fail("exit code 3".into())
    );
    assert_eq!(
        outcome(
            "process.on('uncaughtException', (e) => { if (e.message !== 't') process.exitCode = 4; }); setTimeout(() => { throw new Error('t'); }, 1);"
        ),
        Outcome::Pass
    );
    match outcome("setTimeout(() => { throw new Error('in timer'); }, 1);") {
        Outcome::Fail(why) => assert!(why.starts_with("Error: in timer"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        outcome("setTimeout(() => {}, 60000).unref();"),
        Outcome::Pass
    );
}

#[test]
fn each_file_runs_in_its_own_process() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ok.js"), "require('node:path')").unwrap();
    std::fs::write(dir.path().join("bad.js"), "throw new Error('x')").unwrap();
    assert_eq!(
        run_isolated(&dir.path().join("ok.js"), 0, dir.path()),
        Outcome::Pass
    );
    match run_isolated(&dir.path().join("bad.js"), 0, dir.path()) {
        Outcome::Fail(why) => assert!(
            why.starts_with("Error: x (at Object.<anonymous> (/"),
            "{why}"
        ),
        other => panic!("{other:?}"),
    }
}
