//! Node's own JavaScript library on QuickJS (RFC 0024). The vendored `lib/`
//! runs unmodified: `boot.js` evaluates its per-context scripts and its
//! `internal/bootstrap/realm.js` loader the way Node's C++ startup does, and
//! supplies the native layer that library expects, `internalBinding(name)`.
//! Bindings that only compute are implemented here; every binding with an
//! effect outside the interpreter (files, processes) is a gated host
//! operation, never ambient authority.
use rquickjs::{Ctx, Function, Object, Value};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

mod buffer;
mod encoding;
mod string_bytes;

include!(concat!(env!("OUT_DIR"), "/node_lib.rs"));

/// The vendored release, e.g. `v26.12.1`.
pub(crate) const VERSION: &str = include_str!("../../node/VERSION");

/// Source of a built-in module by id (`path`, `internal/util`).
pub(crate) fn source(id: &str) -> Option<&'static str> {
    BUILTINS
        .binary_search_by(|(candidate, _)| (*candidate).cmp(id))
        .ok()
        .map(|index| BUILTINS[index].1)
}

/// Modules Node requires the `node:` scheme for.
const SCHEME_ONLY: [&str; 6] = ["sea", "sqlite", "test", "test/reporters", "quic", "ffi"];

/// The id a script's import or require names, when it is a public built-in:
/// `node:fs/promises` and `fs/promises` are `fs/promises`.
pub(crate) fn public_id(name: &str) -> Option<&'static str> {
    let (id, scheme) = match name.strip_prefix("node:") {
        Some(id) => (id, true),
        None => (name, false),
    };
    if id.starts_with("internal/") || (!scheme && SCHEME_ONLY.contains(&id)) {
        return None;
    }
    BUILTINS
        .binary_search_by(|(candidate, _)| (*candidate).cmp(id))
        .ok()
        .map(|index| BUILTINS[index].0)
}

/// One JavaScript file per binding, each a `define(name, factory)` statement.
const BINDING_FILES: &[&str] = &[
    // First: a later `define('fs', ...)` replaces this stand-in.
    include_str!("bindings/fs_refused.js"),
    include_str!("bindings/loader.js"),
    include_str!("bindings/errors.js"),
    include_str!("bindings/util.js"),
    include_str!("bindings/types.js"),
    include_str!("bindings/constants.js"),
    include_str!("bindings/misc.js"),
    include_str!("bindings/string_decoder.js"),
    include_str!("bindings/buffer.js"),
    include_str!("bindings/encoding.js"),
    include_str!("bindings/loop.js"),
    include_str!("bindings/async_wrap.js"),
    include_str!("bindings/os.js"),
    include_str!("bindings/credentials.js"),
    include_str!("bindings/process_methods.js"),
    include_str!("bindings/perf.js"),
    include_str!("bindings/worker.js"),
    include_str!("bindings/messaging.js"),
    include_str!("bindings/handles.js"),
    include_str!("bindings/child_process.js"),
    include_str!("bindings/url.js"),
    include_str!("bindings/serdes.js"),
    // Last: it replaces fs_refused.js.
    include_str!("bindings/fs.js"),
];

/// `(env) => ({get, loaders})`: the binding registry with every binding file.
fn bindings_source() -> String {
    let mut source = String::from(include_str!("bindings.js"));
    let marker = "/*BINDING_FILES*/";
    let at = source
        .find(marker)
        .expect("bindings.js marks where binding files go");
    source.replace_range(at..at + marker.len(), &BINDING_FILES.join("\n"));
    source
}

/// The global key under which the realm's public `require` stays reachable
/// for module loading even if a script reassigns `require`.
const REQUIRE_KEY: &str = "bruh.node.require";

/// Loads `node:<id>` ES modules for the public built-ins (see
/// [`module_source`]). The resolver maps every accepted spelling to `node:<id>`.
pub(crate) struct ModuleLoader;
impl rquickjs::loader::Loader for ModuleLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
    ) -> rquickjs::Result<rquickjs::Module<'js, rquickjs::module::Declared>> {
        let Some(id) = public_id(name) else {
            return Err(rquickjs::Error::new_loading(name));
        };
        let source = module_source(ctx, id)?;
        rquickjs::Module::declare(ctx.clone(), name, source)
    }
}

/// The event loop Node's timers and task queues run on; `bindings/loop.js`
/// owns its state. The interpreter loop drives it.
pub(crate) struct EventLoop<'js> {
    origin: std::time::Instant,
    /// `[deadline ms on origin's clock or -1, timer ref, immediate ref]`.
    handle: rquickjs::TypedArray<'js, f64>,
    /// `[count, ref count, has outstanding]`.
    immediates: rquickjs::TypedArray<'js, u32>,
    /// `[has tick scheduled, has rejection to warn]`.
    ticks: rquickjs::TypedArray<'js, i32>,
    turn: Function<'js>,
    after_callback: Function<'js>,
    complete: Function<'js>,
    event: Function<'js>,
    output: Rc<RefCell<Output>>,
    exit: Rc<Cell<Option<i32>>>,
    rejections: Rejections,
    fatal: Rc<RefCell<Option<String>>>,
    watch_main: Function<'js>,
}

/// V8's promise reject events as QuickJS's rejection tracker reports them:
/// `(event, promise, reason)`, event 0 kPromiseRejectWithNoHandler or 1
/// kPromiseHandlerAddedAfterReject. The tracker only records; `bindings/loop.js`
/// hands them to Node's promiseRejectHandler (lib/internal/process/promises.js)
/// at the next callback boundary, never inside the engine's reject path.
type Rejections = Rc<
    RefCell<
        std::collections::VecDeque<(
            i32,
            rquickjs::Persistent<Value<'static>>,
            rquickjs::Persistent<Value<'static>>,
        )>,
    >,
>;

/// QuickJS's host promise rejection tracker, as the runtime takes it.
pub(crate) type RejectionTracker =
    Box<dyn for<'a> Fn(Ctx<'a>, Value<'a>, Value<'a>, bool) + 'static>;

type Sink = Box<dyn FnMut(&str)>;

/// Where `process.stdout` and `process.stderr` go: whole lines to the sink,
/// a partial line kept until its newline or [`EventLoop::flush`].
#[derive(Default)]
struct Output {
    sink: Option<Sink>,
    /// The unfinished line of stdout and of stderr.
    partial: [String; 2],
}

impl Output {
    fn write(&mut self, fd: i32, text: &str) {
        let index = usize::from(fd == 2);
        self.partial[index].push_str(text);
        while let Some(at) = self.partial[index].find('\n') {
            let line: String = self.partial[index].drain(..=at).collect();
            if let Some(sink) = self.sink.as_mut() {
                sink(&line[..line.len() - 1]);
            }
        }
    }

    fn flush(&mut self) {
        for index in 0..2 {
            let line = std::mem::take(&mut self.partial[index]);
            if let (false, Some(sink)) = (line.is_empty(), self.sink.as_mut()) {
                sink(&line);
            }
        }
    }
}

/// The elements of a typed array the loop shares with JavaScript.
fn read<T: Copy + FromBytes, const N: usize>(array: &rquickjs::TypedArray<'_, T>) -> [T; N] {
    // SAFETY: the loop's arrays are created by loop.js, never detached, and
    // not touched by JavaScript while Rust reads them on this thread.
    let bytes = unsafe { array.as_bytes() }.unwrap_or_default();
    let size = std::mem::size_of::<T>();
    std::array::from_fn(|i| {
        bytes
            .get(i * size..(i + 1) * size)
            .map_or_else(T::zero, T::from_bytes)
    })
}

/// Element types of the loop's shared arrays.
trait FromBytes: Sized {
    fn from_bytes(bytes: &[u8]) -> Self;
    fn zero() -> Self;
}
macro_rules! from_bytes {
    ($($t:ty),*) => {$(
        impl FromBytes for $t {
            fn from_bytes(bytes: &[u8]) -> Self {
                <$t>::from_ne_bytes(bytes.try_into().expect("element size"))
            }
            fn zero() -> Self {
                0 as $t
            }
        }
    )*};
}
from_bytes!(f64, u32, i32);

impl<'js> EventLoop<'js> {
    /// Run due timers, then immediates. Whether anything ran.
    pub fn turn(&self) -> rquickjs::Result<bool> {
        self.turn.call(())
    }
    /// Deliver the host's answer to call `id` a binding is waiting for.
    pub fn complete(
        &self,
        id: u32,
        ok: bool,
        meta: String,
        bytes: rquickjs::Value<'js>,
    ) -> rquickjs::Result<()> {
        self.complete.call((id, ok, meta, bytes))
    }
    /// Deliver what host handle `handle` (a running child) did: `kind` is
    /// `stdout`, `stderr` or `exit`.
    pub fn event(
        &self,
        handle: u32,
        kind: &str,
        meta: String,
        bytes: rquickjs::Value<'js>,
    ) -> rquickjs::Result<()> {
        self.event.call((handle, kind, meta, bytes))
    }
    /// How long until there is loop work: `Some(ZERO)` now, `None` never.
    pub fn timeout(&self) -> Option<std::time::Duration> {
        let [count, _, _] = read::<u32, 3>(&self.immediates);
        let [deadline, _, _, _, _, pending] = read::<f64, 6>(&self.handle);
        if count > 0 || pending > 0.0 {
            return Some(std::time::Duration::ZERO);
        }
        if deadline < 0.0 {
            return None;
        }
        let now = self.origin.elapsed().as_secs_f64() * 1000.0;
        Some(std::time::Duration::from_secs_f64(
            (deadline - now).max(0.0) / 1000.0,
        ))
    }
    /// Whether host or loop handles (children, MessagePorts) are active.
    #[cfg(test)]
    pub fn has_handles(&self) -> bool {
        let [_, _, _, host_handles, handles, _] = read::<f64, 6>(&self.handle);
        host_handles > 0.0 || handles > 0.0
    }
    /// Whether a referenced timer or immediate keeps the script running
    /// (`uv_loop_alive`).
    pub fn alive(&self) -> bool {
        let [
            deadline,
            timer_ref,
            immediate_ref,
            host_handles,
            handles,
            pending,
        ] = read::<f64, 6>(&self.handle);
        let [_, ref_count, _] = read::<u32, 3>(&self.immediates);
        (deadline >= 0.0 && timer_ref != 0.0)
            || (immediate_ref != 0.0 && ref_count > 0)
            || host_handles > 0.0
            || handles > 0.0
            || pending > 0.0
    }
    /// Microtasks and `process.nextTick` work after a callback from the host,
    /// or once the microtask queue is empty. Whether ticks ran.
    /// Send the script's stdout and stderr to `sink`, one line per call.
    /// Without a sink they are discarded.
    pub fn set_output(&self, sink: impl FnMut(&str) + 'static) {
        self.output.borrow_mut().sink = Some(Box::new(sink));
    }
    /// The code the script passed to `process.exit` (`reallyExit`): it has
    /// ended, and nothing more of it runs.
    pub fn exit_code(&self) -> Option<i32> {
        self.exit.get()
    }
    /// For after the script: flushes the output and answers the exit code,
    /// usable outside the context's scope.
    pub fn finisher(&self) -> impl Fn() -> Option<i32> + 'static {
        let (output, exit, rejections) = (
            self.output.clone(),
            self.exit.clone(),
            self.rejections.clone(),
        );
        move || {
            // Undelivered events hold values the runtime must not outlive.
            rejections.borrow_mut().clear();
            output.borrow_mut().flush();
            exit.get()
        }
    }
    /// The tracker to install on the runtime (`set_host_promise_rejection_tracker`)
    /// so Node's promises.js sees unhandled rejections.
    pub fn rejection_tracker(&self) -> RejectionTracker {
        let queue = self.rejections.clone();
        Box::new(move |ctx, promise, reason, handled| {
            let reason = if handled {
                Value::new_undefined(ctx.clone())
            } else {
                reason
            };
            queue.borrow_mut().push_back((
                i32::from(handled),
                rquickjs::Persistent::save(&ctx, promise),
                rquickjs::Persistent::save(&ctx, reason),
            ));
        })
    }
    /// The error that ended the script: an exception nothing handled
    /// (TriggerUncaughtException found no listener), as its stack text.
    /// Report the main module's rejection as an uncaught exception.
    pub fn watch_main(&self, promise: &rquickjs::Promise<'js>) -> rquickjs::Result<()> {
        self.watch_main.call((promise.clone(),))
    }
    pub fn fatal(&self) -> Option<String> {
        self.fatal.borrow().clone()
    }
    pub fn after_callback(&self) -> rquickjs::Result<bool> {
        let [tick, rejection] = read::<i32, 2>(&self.ticks);
        if tick == 0 && rejection == 0 && self.rejections.borrow().is_empty() {
            return Ok(false);
        }
        self.after_callback.call(())
    }
}

/// Run Node's bootstrap in `ctx` and install the global `require`.
pub(crate) fn boot<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<EventLoop<'js>> {
    let natives = Object::new(ctx.clone())?;
    // First: everything after captures the V8-shaped Error.
    natives.set("stack", stack::install(ctx)?)?;
    natives.set("version", VERSION.trim())?;
    // The host's filesystem, when the interpreter installed it (lib.rs):
    // `fs(request, data)` returns a call id answered through `complete`,
    // `fsSync(request, data)` blocks for `[ok, meta, bytes]`.
    let globals = ctx.globals();
    // Likewise `child(request, data)` and `childSync(request, data)` for
    // child processes; a running child's events arrive through `event`.
    // `cwd`: the host's working directory, which relative paths resolve
    // against and `process.cwd()` reports.
    for (global, native) in [
        ("__fs", "fs"),
        ("__fsSync", "fsSync"),
        ("__child", "child"),
        ("__childSync", "childSync"),
        ("__watchSync", "watchSync"),
        ("__cwd", "cwd"),
        ("__heapBytes", "heapBytes"),
        ("__execSync", "processSync"),
    ] {
        let value: Value = globals.get(global)?;
        if !value.is_undefined() {
            natives.set(native, value)?;
            globals.remove(global)?;
        }
    }
    natives.set("constants", constants::build(ctx)?)?;
    // strerror(3) without the "(os error N)" suffix, for fs's ErrnoException.
    natives.set(
        "strerror",
        Function::new(ctx.clone(), |errno: i32| {
            let text = std::io::Error::from_raw_os_error(errno).to_string();
            match text.find(" (os error") {
                Some(at) => text[..at].to_string(),
                None => text,
            }
        })?,
    )?;
    let scratchpad: Option<String> = globals.get("__scratchpad")?;
    globals.remove("__scratchpad")?;
    os::install(ctx, &natives, scratchpad.clone())?;
    url::install(ctx, &natives)?;
    natives.set(
        "platform",
        match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            os => os,
        },
    )?;
    natives.set(
        "arch",
        match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            "x86" => "ia32",
            arch => arch,
        },
    )?;
    natives.set("pid", std::process::id())?;
    natives.set("buffer", buffer::natives(ctx)?)?;
    natives.set("string_decoder", encoding::string_decoder(ctx)?)?;
    natives.set("encoding_binding", encoding::encoding_binding(ctx)?)?;
    // The script's own copy of bruh's environment (see boot.js).
    natives.set(
        "env",
        std::env::vars_os()
            .filter(|(key, _)| key != bruh_core::process::SCRATCH_ENV)
            .map(|(key, value)| {
                vec![
                    key.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                ]
            })
            .chain(scratchpad.map(|path| vec![bruh_core::process::SCRATCH_ENV.into(), path]))
            .collect::<Vec<_>>(),
    )?;
    natives.set("util", util::natives(ctx)?)?;
    let origin = std::time::Instant::now();
    process::install(ctx, &natives, origin)?;
    natives.set("cliOptions", include_str!("cli_options.json"))?;
    let output = Rc::new(RefCell::new(Output::default()));
    {
        let output = output.clone();
        natives.set(
            "write",
            Function::new(ctx.clone(), move |fd: i32, text: String| {
                output.borrow_mut().write(fd, &text)
            })?,
        )?;
    }
    let rejections: Rejections = Rc::default();
    {
        let rejections = rejections.clone();
        natives.set(
            "takeRejections",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>| -> rquickjs::Result<Vec<Value<'js>>> {
                    let taken: Vec<_> = rejections.borrow_mut().drain(..).collect();
                    let mut out = Vec::with_capacity(taken.len() * 3);
                    for (event, promise, reason) in taken {
                        out.push(Value::new_int(ctx.clone(), event));
                        out.push(promise.restore(&ctx)?);
                        out.push(reason.restore(&ctx)?);
                    }
                    Ok(out)
                },
            )?,
        )?;
    }
    // TriggerUncaughtException with no handler: Node reports and exits. Here
    // the script ends with `text`, thrown as what no `catch` stops.
    let fatal: Rc<RefCell<Option<String>>> = Rc::default();
    {
        let fatal = fatal.clone();
        natives.set(
            "fatal",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, text: String| -> rquickjs::Result<()> {
                    fatal.borrow_mut().get_or_insert_with(|| text.clone());
                    let error = rquickjs::Exception::from_message(ctx.clone(), &text)?;
                    error.set("stack", text)?;
                    // SAFETY: `error` is a live Error object of this context.
                    unsafe {
                        rquickjs::qjs::JS_SetUncatchableError(
                            ctx.as_raw().as_ptr(),
                            error.as_value().as_raw(),
                        )
                    };
                    Err(ctx.throw(error.into_value()))
                },
            )?,
        )?;
    }
    // reallyExit: record the code and throw what no `catch` or `finally`
    // stops; the interpreter loop sees the code and ends the script.
    let exit = Rc::new(Cell::new(None));
    {
        let exit = exit.clone();
        natives.set(
            "exit",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, code: i32| -> rquickjs::Result<()> {
                    exit.set(Some(code));
                    let error = rquickjs::Exception::from_message(
                        ctx.clone(),
                        &format!("process.exit({code})"),
                    )?;
                    // SAFETY: `error` is a live Error object of this context.
                    unsafe {
                        rquickjs::qjs::JS_SetUncatchableError(
                            ctx.as_raw().as_ptr(),
                            error.as_value().as_raw(),
                        )
                    };
                    Err(ctx.throw(error.into_value()))
                },
            )?,
        )?;
    }
    natives.set(
        "now",
        Function::new(ctx.clone(), move || origin.elapsed().as_secs_f64() * 1000.0)?,
    )?;
    natives.set(
        "runMicrotasks",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>| while ctx.execute_pending_job() {},
        )?,
    )?;
    natives.set(
        "ids",
        BUILTINS.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
    )?;
    natives.set(
        "compile",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, id: String, params: String| -> rquickjs::Result<Value<'js>> {
                let Some(body) = source(&id) else {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        &format!("No such built-in module: {id}"),
                    ));
                };
                bytecode::eval(
                    &ctx,
                    &format!("{id}\0{params}"),
                    &format!("node:{id}"),
                    &format!("(function ({params}) {{{body}\n}})"),
                )
            },
        )?,
    )?;
    let boot: Function = ctx.eval(
        include_str!("boot.js")
            .replace("BINDINGS_JS", &bindings_source())
            .replace("MAIN_THREAD_JS", include_str!("main_thread.js")),
    )?;
    let realm: Object = boot.call((natives,))?;
    // Tests reach `internalBinding` and the internal loader through this;
    // not enumerable, so Node's leaked-global check does not see it.
    #[cfg(test)]
    {
        // Not enumerable: Node's tests check for leaked globals.
        let define: Function = ctx.eval(
            "(value) => Object.defineProperty(globalThis, '__realm', { value, configurable: true, writable: true })",
        )?;
        define.call::<_, ()>((realm.clone(),))?;
    }
    let event_loop: Object = realm.get("loop")?;
    Ok(EventLoop {
        output,
        exit,
        rejections,
        fatal,
        watch_main: event_loop.get("watchMain")?,
        origin,
        handle: event_loop.get("handle")?,
        immediates: event_loop.get("immediateInfo")?,
        ticks: event_loop.get("tickInfo")?,
        turn: event_loop.get("turn")?,
        after_callback: event_loop.get("afterCallback")?,
        complete: realm.get("complete")?,
        event: realm.get("event")?,
    })
}

/// Source of the ES module for public built-in `id`: its CommonJS exports as
/// the default export, and each key that is an identifier as a named export,
/// as Node's ESM loader exposes built-ins.
pub(crate) fn module_source<'js>(ctx: &Ctx<'js>, id: &str) -> rquickjs::Result<String> {
    let require: Function = ctx.eval(format!("globalThis[Symbol.for({REQUIRE_KEY:?})]"))?;
    let exports: Value = require.call((format!("node:{id}"),))?;
    let mut names = Vec::new();
    if let Some(object) = exports.as_object() {
        for key in object.keys::<String>() {
            let key = key?;
            if key != "default" && crate::aliases::identifier(&key) {
                names.push(key);
            }
        }
    }
    let mut module = format!(
        "const m = globalThis[Symbol.for({REQUIRE_KEY:?})]({:?});\nexport default m;\n",
        format!("node:{id}")
    );
    for name in names {
        module.push_str(&format!("export const {name} = m.{name};\n"));
    }
    Ok(module)
}

mod bytecode;
mod constants;
mod os;
mod process;
mod stack;
mod sys;
mod url;
mod util;
mod uv_errors;

#[cfg(test)]
mod buffer_tests;
#[cfg(test)]
mod conformance;
#[cfg(test)]
mod conformance_child;
#[cfg(test)]
mod fs_tests;
#[cfg(test)]
mod os_tests;
#[cfg(test)]
mod tests;
