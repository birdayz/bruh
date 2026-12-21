//! Invocation-scoped ESM resolution and loading. Resolution chooses an identity;
//! loading fetches bounded source through the host; transformation is independent
//! of both. A later package resolver can feed the same file loader without giving
//! the interpreter ambient filesystem or package-manager authority.
use crate::{NodeHost, Response, ScriptError, SourceLimits, transform};
use bruh_core::fs_op::{self, Request, Response as FsResponse};
use rquickjs::{Ctx, Exception, Function, Module, loader::ImportAttributes, module::Declared};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    rc::Rc,
};
use url::Url;

// Module identities are retained outside the guest heap too. Bound dynamic
// specifiers/queries independently of file contents and the number of modules.
const URL_BYTES: usize = 16 * 1024;

pub(crate) fn file_specifier(name: &str) -> bool {
    name.get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
}

#[derive(Clone)]
pub(crate) struct Modules(Rc<RefCell<State>>);

struct State {
    entry: Option<Url>,
    host: Option<NodeHost>,
    limits: SourceLimits,
    attempted: BTreeSet<String>,
    bytes: usize,
    maps: BTreeMap<String, oxc_sourcemap::SourceMap<'static>>,
    /// The authored entry script, for diagnosing files it wrote.
    script: Rc<str>,
}

struct Failure {
    code: String,
    message: String,
    resource: Option<String>,
}
impl Failure {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            resource: None,
        }
    }
    fn throw(self, ctx: &Ctx<'_>) -> rquickjs::Error {
        let exception = (|| {
            let error = Exception::from_message(ctx.clone(), &self.message)?;
            error.set("code", self.code)?;
            if let Some(resource) = self.resource {
                error.set("permission", "FileSystemRead")?;
                error.set("resource", resource)?;
            }
            Ok::<_, rquickjs::Error>(error)
        })();
        match exception {
            Ok(error) => error.throw(),
            Err(error) => error,
        }
    }
}

impl Modules {
    pub(crate) fn new(cwd: Option<&Path>, limits: SourceLimits, script: &str) -> Self {
        Self(Rc::new(RefCell::new(State {
            entry: cwd.and_then(|cwd| Url::from_file_path(cwd.join("__bruh_script__.ts")).ok()),
            host: None,
            limits,
            attempted: BTreeSet::new(),
            bytes: script.len(),
            maps: BTreeMap::new(),
            script: script.into(),
        })))
    }

    pub(crate) fn set_host(&self, host: NodeHost) {
        self.0.borrow_mut().host = Some(host);
    }

    /// Native fs waits use the same admission, queue budget, cancellation,
    /// deadline and response stash as Node's synchronous filesystem APIs.
    fn fs(&self, request: Request) -> Result<FsResponse, Failure> {
        let resource = request
            .admissions()
            .first()
            .map(|(_, path)| path.display().to_string());
        let host = self.0.borrow().host.clone().ok_or_else(|| {
            Failure::new(
                "ERR_ACCESS_DENIED",
                "the module filesystem is not available",
            )
        })?;
        let id = host
            .submitter
            .submit(|id| crate::Request::Fs { id, request })
            .map_err(|error| Failure::new("ERR_SCRIPT_EXECUTION", error.to_string()))?;
        let response = crate::wait_sync(&host, id)
            .map_err(|error| Failure::new("ERR_SCRIPT_EXECUTION", error.to_string()))?;
        match response {
            Response::Fs(Ok(response)) => Ok(response),
            Response::Fs(Err(error)) => {
                let mut failure = match &error {
                    fs_op::Error::Denied(_) => Failure::new("ERR_ACCESS_DENIED", error.to_string()),
                    fs_op::Error::Os { errno, .. } => Failure::new(
                        if *errno == libc::ENOENT {
                            "ERR_MODULE_NOT_FOUND".to_owned()
                        } else {
                            bruh_core::process_run::errno_code(*errno)
                        },
                        error.to_string(),
                    ),
                };
                if matches!(error, fs_op::Error::Denied(_)) {
                    failure.resource = resource;
                }
                Err(failure)
            }
            _ => Err(Failure::new(
                "ERR_SCRIPT_EXECUTION",
                "unexpected module filesystem response",
            )),
        }
    }

    fn entry(&self) -> String {
        self.0
            .borrow()
            .entry
            .as_ref()
            .map_or_else(|| "bruh:script".into(), ToString::to_string)
    }

    /// Pure URL selection precedes host-backed realpath. Only explicit paths
    /// and local file URLs are accepted; this is where future package resolution
    /// belongs, not in the source transformer or the file loader.
    fn url(&self, base: &str, name: &str) -> Result<Url, Failure> {
        let parsed = if file_specifier(name) {
            Url::parse(name)
        } else if name.starts_with('/') {
            Url::parse("file:///").and_then(|base| base.join(name))
        } else if name.starts_with("./") || name.starts_with("../") {
            let base = if base == "script.js" {
                self.entry()
            } else {
                base.to_owned()
            };
            let base = Url::parse(&base).map_err(|_| Failure::new(
                "ERR_INVALID_MODULE_SPECIFIER",
                "Relative imports require an authored module referrer; eval/Function code must use an absolute file URL resolved by import.meta.resolve in module code",
            ))?;
            base.join(name)
        } else {
            return Err(Failure::new(
                if Url::parse(name).is_ok() {
                    "ERR_UNSUPPORTED_ESM_URL_SCHEME"
                } else {
                    "ERR_MODULE_NOT_FOUND"
                },
                format!(
                    "Unsupported module '{name}': use an explicit local path, bruh or a Node built-in; npm packages and remote imports are unavailable"
                ),
            ));
        };
        let url = parsed.map_err(|error| {
            Failure::new(
                "ERR_INVALID_MODULE_SPECIFIER",
                format!("Invalid module '{name}': {error}"),
            )
        })?;
        if url.scheme() != "file" || url.host_str().is_some_and(|host| host != "localhost") {
            return Err(Failure::new(
                "ERR_UNSUPPORTED_ESM_URL_SCHEME",
                format!("Only local file URLs are supported: {url}"),
            ));
        }
        if url.as_str().len() > URL_BYTES {
            return Err(Failure::new(
                "ERR_SCRIPT_SOURCE_LIMIT",
                format!("resolved module URL byte limit exceeded ({URL_BYTES} bytes)"),
            ));
        }
        let lower = url.path().to_ascii_lowercase();
        if lower.contains("%2f") || lower.contains("%5c") || lower.contains("%00") {
            return Err(Failure::new(
                "ERR_INVALID_MODULE_SPECIFIER",
                format!("Encoded separators or null bytes in module URL: {url}"),
            ));
        }
        Ok(url)
    }

    fn resolve(&self, base: &str, name: &str) -> Result<String, Failure> {
        if name.contains('\0') {
            return Err(Failure::new(
                "ERR_INVALID_MODULE_SPECIFIER",
                "module specifier must not contain null bytes",
            ));
        }
        if name.len() > URL_BYTES {
            return Err(Failure::new(
                "ERR_SCRIPT_SOURCE_LIMIT",
                format!("module specifier byte limit exceeded ({URL_BYTES} bytes)"),
            ));
        }
        if let Some(name) = crate::node::canonical(name) {
            return Ok(name.to_owned());
        }
        if let Some(id) = crate::realm::public_id(name) {
            return Ok(format!("node:{id}"));
        }
        let url = self.url(base, name)?;
        format_of(url.as_str())?;
        let path = url.to_file_path().map_err(|_| {
            Failure::new(
                "ERR_INVALID_MODULE_SPECIFIER",
                format!("Invalid file URL: {url}"),
            )
        })?;
        let path = match self.fs(Request::RealPath { path }) {
            Ok(FsResponse::Path(path)) => path,
            // Modern Node import.meta.resolve also returns URLs for missing
            // files. Importing the URL still performs a gated open and fails.
            Err(error) if matches!(error.code.as_str(), "ERR_MODULE_NOT_FOUND" | "ENOTDIR") => {
                return Ok(url.into());
            }
            Err(error) => return Err(error),
            _ => {
                return Err(Failure::new(
                    "ERR_SCRIPT_EXECUTION",
                    "unexpected realpath response",
                ));
            }
        };
        let path = PathBuf::from(std::ffi::OsString::from_vec(path));
        let mut canonical = Url::from_file_path(&path).map_err(|_| {
            Failure::new(
                "ERR_INVALID_MODULE_SPECIFIER",
                "host returned a non-absolute module path",
            )
        })?;
        canonical.set_query(url.query());
        canonical.set_fragment(url.fragment());
        format_of(canonical.as_str())?;
        if canonical.as_str().len() > URL_BYTES {
            return Err(Failure::new(
                "ERR_SCRIPT_SOURCE_LIMIT",
                format!("resolved module URL byte limit exceeded ({URL_BYTES} bytes)"),
            ));
        }
        Ok(canonical.into())
    }

    pub(crate) fn metadata<'js>(
        &self,
        ctx: &Ctx<'js>,
        module: &Module<'js, Declared>,
        name: &str,
    ) -> rquickjs::Result<()> {
        let url = if name == "script.js" {
            self.entry()
        } else {
            name.to_owned()
        };
        let meta = module.meta()?;
        meta.set("url", url.clone())?;
        meta.set("main", name == "script.js")?;
        if let Ok(url) = Url::parse(&url)
            && let Ok(path) = url.to_file_path()
        {
            meta.set("filename", path.to_string_lossy().as_ref())?;
            if let Some(parent) = path.parent() {
                meta.set("dirname", parent.to_string_lossy().as_ref())?;
            }
        }
        let modules = self.clone();
        let base = name.to_owned();
        meta.set(
            "resolve",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, name: String| {
                modules
                    .resolve(&base, &name)
                    .map_err(|error| error.throw(&ctx))
            })?,
        )?;
        Ok(())
    }

    fn read(&self, name: &str) -> Result<Vec<u8>, Failure> {
        let (per_source, total_limit, remaining) = {
            let mut state = self.0.borrow_mut();
            if !state.attempted.contains(name) {
                // The inline source is the first module.
                if state.attempted.len() >= state.limits.modules - 1 {
                    return Err(Failure::new(
                        "ERR_SCRIPT_SOURCE_LIMIT",
                        format!(
                            "module count limit exceeded ({} modules; script.source.modules)",
                            state.limits.modules
                        ),
                    ));
                }
                state.attempted.insert(name.to_owned());
            }
            (
                state.limits.bytes,
                state.limits.total_bytes,
                state.limits.total_bytes.saturating_sub(state.bytes),
            )
        };
        let max = per_source.min(remaining);
        let limit_error = || {
            Failure::new(
                "ERR_SCRIPT_SOURCE_LIMIT",
                if per_source <= remaining {
                    format!(
                        "source byte limit exceeded ({per_source} bytes; script.source.bytes): {name}"
                    )
                } else {
                    format!(
                        "total source byte limit exceeded ({total_limit} bytes; {remaining} remaining; script.source.total_bytes): {name}"
                    )
                },
            )
        };
        let path = Url::parse(name)
            .ok()
            .and_then(|url| url.to_file_path().ok())
            .ok_or_else(|| {
                Failure::new(
                    "ERR_INVALID_MODULE_SPECIFIER",
                    format!("Invalid file URL: {name}"),
                )
            })?;
        let resource = path.display().to_string();
        let FsResponse::Fd(fd) = self.fs(Request::Open {
            path,
            flags: libc::O_RDONLY | libc::O_NONBLOCK,
            mode: 0,
        })?
        else {
            return Err(Failure::new(
                "ERR_SCRIPT_EXECUTION",
                "unexpected open response",
            ));
        };
        let read = (|| {
            let FsResponse::Stat(stat) = self.fs(Request::Fstat { fd })? else {
                return Err(Failure::new(
                    "ERR_SCRIPT_EXECUTION",
                    "unexpected fstat response",
                ));
            };
            // mode_t is u16 on macOS.
            #[allow(clippy::unnecessary_cast)]
            if stat.mode & (libc::S_IFMT as u32) != libc::S_IFREG as u32 {
                return Err(Failure::new(
                    "ERR_UNSUPPORTED_DIR_IMPORT",
                    format!("Modules must be regular files: {name}"),
                ));
            }
            if stat.size > max as u64 {
                return Err(limit_error());
            }
            let mut bytes = Vec::new();
            loop {
                let length = max
                    .saturating_sub(bytes.len())
                    .saturating_add(1)
                    .min(64 * 1024);
                let FsResponse::Bytes(chunk) = self.fs(Request::Read {
                    fd,
                    length,
                    position: None,
                })?
                else {
                    return Err(Failure::new(
                        "ERR_SCRIPT_EXECUTION",
                        "unexpected read response",
                    ));
                };
                if chunk.is_empty() {
                    break;
                }
                if chunk.len() > length || chunk.len() > max.saturating_sub(bytes.len()) {
                    return Err(limit_error());
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        })();
        // Close even on invalid format/size or a failed read. A cancelled host
        // owns the final cleanup if it no longer accepts close requests.
        let closed = self.fs(Request::Close { fd });
        let bytes = read.map_err(|mut failure: Failure| {
            if failure.code == "ERR_ACCESS_DENIED" && failure.resource.is_none() {
                failure.resource = Some(resource);
            }
            failure
        })?;
        closed?;
        self.0.borrow_mut().bytes += bytes.len();
        Ok(bytes)
    }

    pub(crate) fn remap(&self, mut error: ScriptError) -> ScriptError {
        let state = self.0.borrow();
        for (name, map) in &state.maps {
            error = transform::remap_module(error, map, name, name);
        }
        if state.maps.is_empty() {
            transform::authored_stack(error)
        } else {
            let names: Vec<_> = state.maps.keys().map(String::as_str).collect();
            transform::authored_stack_modules(error, &names)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    JavaScript,
    Json,
}
fn format_of(name: &str) -> Result<Format, Failure> {
    let path = Url::parse(name)
        .ok()
        .and_then(|url| url.to_file_path().ok());
    match path
        .as_ref()
        .and_then(|path| path.extension())
        .and_then(|extension| extension.to_str())
    {
        Some("ts" | "mts" | "js" | "mjs") => Ok(Format::JavaScript),
        Some("json") => Ok(Format::Json),
        _ => Err(Failure::new(
            "ERR_UNKNOWN_FILE_EXTENSION",
            format!(
                "Unsupported module extension: {name}; use .ts, .mts, .js, .mjs or .json (ES modules only)"
            ),
        )),
    }
}

fn attributes(name: &str, attributes: Option<ImportAttributes<'_>>) -> Result<(), Failure> {
    let mut kind = None;
    if let Some(attributes) = attributes {
        let mut type_seen = false;
        for key in attributes.keys() {
            let key = key.map_err(|error| {
                Failure::new("ERR_IMPORT_ATTRIBUTE_UNSUPPORTED", error.to_string())
            })?;
            if key != "type" || type_seen {
                return Err(Failure::new(
                    "ERR_IMPORT_ATTRIBUTE_UNSUPPORTED",
                    format!("Unsupported import attribute '{key}'"),
                ));
            }
            type_seen = true;
        }
        kind = attributes
            .get_type()
            .map_err(|error| Failure::new("ERR_IMPORT_ATTRIBUTE_UNSUPPORTED", error.to_string()))?;
        // Atom-to-string conversion in the binding can truncate a key at NUL.
        // Exactly one real 'type' property must back the reported key; distinct
        // keys must not collapse into an accepted attribute or disappear.
        if type_seen && kind.is_none() {
            return Err(Failure::new(
                "ERR_IMPORT_ATTRIBUTE_UNSUPPORTED",
                "Unsupported import attribute key",
            ));
        }
    }
    let json = name.starts_with("file:") && format_of(name)? == Format::Json;
    match (json, kind.as_deref()) {
        (true, Some("json")) | (false, None) => Ok(()),
        (true, None) => Err(Failure::new(
            "ERR_IMPORT_ATTRIBUTE_MISSING",
            format!("JSON module '{name}' requires with {{ type: 'json' }}"),
        )),
        (false, Some("json")) => Err(Failure::new(
            "ERR_IMPORT_ATTRIBUTE_TYPE_INCOMPATIBLE",
            format!("Module '{name}' is not JSON"),
        )),
        (_, Some(kind)) => Err(Failure::new(
            "ERR_IMPORT_ATTRIBUTE_UNSUPPORTED",
            format!("Unsupported import type '{kind}'"),
        )),
    }
}

pub(crate) struct Resolver(pub Modules);
impl rquickjs::loader::Resolver for Resolver {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        attrs: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let name = self
            .0
            .resolve(base, name)
            .map_err(|error| error.throw(ctx))?;
        // Check on every import, before QuickJS can return a cached module.
        attributes(&name, attrs).map_err(|error| error.throw(ctx))?;
        Ok(name)
    }
}

pub(crate) struct Loader(pub Modules);
impl rquickjs::loader::Loader for Loader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        attrs: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        if !name.starts_with("file:") {
            return Err(rquickjs::Error::new_loading(name));
        }
        attributes(name, attrs).map_err(|error| error.throw(ctx))?;
        let bytes = self.0.read(name).map_err(|error| error.throw(ctx))?;
        let text = String::from_utf8(bytes).map_err(|_| {
            Failure::new(
                "ERR_INVALID_MODULE_SOURCE",
                format!("Module is not UTF-8: {name}"),
            )
            .throw(ctx)
        })?;
        let (limits, script) = {
            let state = self.0.0.borrow();
            (state.limits.clone(), state.script.clone())
        };
        crate::check_complexity(&text, &limits).map_err(|error| {
            Failure::new("ERR_SCRIPT_SOURCE_LIMIT", format!("{name}: {error}")).throw(ctx)
        })?;
        let module = match format_of(name).map_err(|error| error.throw(ctx))? {
            Format::JavaScript => {
                let transformed =
                    transform::transpile_module(&text, name, Some(&script)).map_err(|error| {
                        Failure::new("ERR_INVALID_MODULE_SOURCE", format!("{name}: {error}"))
                            .throw(ctx)
                    })?;
                let source_key =
                    rquickjs::Symbol::new_global(ctx.clone(), "bruh.node.registerSource")?;
                let register: Function = ctx.globals().get(source_key.as_atom())?;
                register.call::<_, ()>((name, transformed.code.as_str()))?;
                self.0
                    .0
                    .borrow_mut()
                    .maps
                    .insert(name.to_owned(), transformed.map);
                Module::declare(ctx.clone(), name, transformed.code)?
            }
            Format::Json => {
                // Use the engine's parser, not a guest-replaceable JSON.parse;
                // a JS object literal would also mishandle a '__proto__' key.
                let json = text.strip_prefix('\u{feff}').unwrap_or(&text);
                let value = ctx.json_parse(json.as_bytes()).map_err(|error| {
                    let error = crate::js_error(ctx, error);
                    Failure::new(
                        "ERR_INVALID_MODULE_SOURCE",
                        format!("Invalid JSON in {name}: {error}"),
                    )
                    .throw(ctx)
                })?;
                let module = Module::declare(
                    ctx.clone(),
                    name,
                    "const value = import.meta.__bruh_json; delete import.meta.__bruh_json; export default value;",
                )?;
                module.meta()?.set("__bruh_json", value)?;
                module
            }
        };
        self.0.metadata(ctx, &module, name)?;
        Ok(module)
    }
}
