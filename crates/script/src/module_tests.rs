//! Local ESM through the same gated filesystem seam as Node's fs; no network.
use super::{Host, Limits, Operation, SourceLimits, execute};
use bruh_core::fs_op::{self, Access, Request};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use url::Url;

#[derive(Clone, Copy, Debug)]
enum Refuse {
    Realpath,
    Open,
    Read,
}

struct LocalModules {
    cwd: tempfile::TempDir,
    files: fs_op::Files,
    requests: Mutex<Vec<Request>>,
    refusals: Mutex<Vec<Request>>,
    open_files: Mutex<HashSet<u64>>,
    refuse: Option<Refuse>,
    allow_writes: bool,
    stat_override: Option<fs_op::Stat>,
    effects: AtomicUsize,
}

#[async_trait::async_trait]
impl Host for LocalModules {
    fn operations(&self) -> Vec<Operation> {
        vec![Operation {
            name: "effect".into(),
            description: "Count an admitted effect".into(),
            input_schema: json!({"type":"object"}),
            output_schema: Some(json!({"type":"integer"})),
            mcp: None,
        }]
    }

    async fn call(&self, name: &str, _: Value) -> Result<Value, String> {
        assert_eq!(name, "effect");
        Ok(json!(self.effects.fetch_add(1, Ordering::SeqCst) + 1))
    }

    async fn fs(&self, request: Request) -> Result<fs_op::Response, fs_op::Error> {
        self.requests.lock().unwrap().push(request.clone());
        let refused = matches!(
            (self.refuse, &request),
            (Some(Refuse::Realpath), Request::RealPath { .. })
                | (Some(Refuse::Open), Request::Open { .. })
                | (Some(Refuse::Read), Request::Read { .. })
        ) || (!self.allow_writes
            && request
                .admissions()
                .iter()
                .any(|(access, _)| *access == Access::Write));
        if refused {
            self.refusals.lock().unwrap().push(request);
            return Err(fs_op::Error::Denied(
                "fixture filesystem gate refused the request".into(),
            ));
        }
        let closed = match &request {
            Request::Close { fd } => Some(*fd),
            _ => None,
        };
        let is_stat = matches!(request, Request::Fstat { .. });
        let mut result = fs_op::run_local(request, self.cwd.path(), &self.files);
        if is_stat && let Some(stat) = &self.stat_override {
            result = Ok(fs_op::Response::Stat(stat.clone()));
        }
        if let Ok(response) = &result {
            let mut open = self.open_files.lock().unwrap();
            if let fs_op::Response::Fd(fd) = response {
                assert!(open.insert(*fd));
            }
            if let Some(fd) = closed {
                assert!(open.remove(&fd), "closing an untracked module handle");
            }
        }
        result
    }

    fn cwd(&self) -> Option<PathBuf> {
        Some(self.cwd.path().to_owned())
    }
}

impl LocalModules {
    fn new(refuse: Option<Refuse>) -> Arc<Self> {
        Arc::new(Self {
            cwd: tempfile::tempdir().unwrap(),
            files: fs_op::Files::default(),
            requests: Mutex::new(Vec::new()),
            refusals: Mutex::new(Vec::new()),
            open_files: Mutex::new(HashSet::new()),
            refuse,
            allow_writes: false,
            stat_override: None,
            effects: AtomicUsize::new(0),
        })
    }

    fn put(&self, name: &str, source: impl AsRef<[u8]>) {
        let path = self.cwd.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }

    fn url(&self, name: &str) -> String {
        Url::from_file_path(self.cwd.path().join(name))
            .unwrap()
            .into()
    }

    fn effects(&self) -> usize {
        self.effects.load(Ordering::SeqCst)
    }
}

fn limits(source: SourceLimits) -> Limits {
    Limits {
        source,
        wall_time: Duration::from_secs(60),
        ..Limits::default()
    }
}

async fn run(source: &str, host: Arc<LocalModules>) -> Value {
    execute(source, host, limits(SourceLimits::default()))
        .await
        .unwrap_or_else(|error| panic!("{error}"))
        .value
}

#[tokio::test]
async fn source_extensions_and_reexports_resolve_from_the_importer_not_chdir() {
    let host = LocalModules::new(None);
    host.put("package.json", r#"{"type":"commonjs"}"#);
    host.put(
        "lib/start.ts",
        "export { answer } from './inner/value.mts'; export { default as kind } from './plain.js';",
    );
    host.put(
        "lib/inner/value.mts",
        "import number from '../number.mjs'; export const answer: number = number + 1;",
    );
    host.put("lib/number.mjs", "export default 41;");
    host.put("lib/plain.js", "export default 'esm despite package.json';");
    host.put(
        "number.mjs",
        "throw new Error('resolved from the wrong directory');",
    );
    std::fs::create_dir(host.cwd.path().join("elsewhere")).unwrap();
    let value = run(
        r#"
        import { answer, kind } from './lib/start.ts';
        process.chdir('./elsewhere');
        const again = await import('./lib/start.ts');
        return { answer, kind, again: again.answer };
        "#,
        host.clone(),
    )
    .await;
    assert_eq!(
        value,
        json!({"answer":42,"kind":"esm despite package.json","again":42})
    );
    assert!(host.open_files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cycles_reexports_live_bindings_and_top_level_await_keep_esm_semantics() {
    let host = LocalModules::new(None);
    host.put("a.ts", "import { get } from './b.mjs'; export let count: number = 1; export function increment() { count++; } export function throughCycle() { return get(); }");
    host.put(
        "b.mjs",
        "import { count } from './a.ts'; export function get() { return count; }",
    );
    host.put("barrel.mts", "export * from './a.ts';");
    host.put(
        "ready.ts",
        "import { tools } from 'bruh'; export const ready: number = await tools.effect({});",
    );
    let value = run(
        r#"
        import { count, increment, throughCycle } from './barrel.mts';
        import { ready } from './ready.ts';
        const before = count;
        increment();
        export default { before, after: count, cycle: throughCycle(), ready };
        "#,
        host.clone(),
    )
    .await;
    assert_eq!(value, json!({"before":1,"after":2,"cycle":2,"ready":1}));
    assert_eq!(host.effects(), 1);
}

#[tokio::test]
async fn canonical_aliases_share_instances_queries_do_not_and_executions_are_fresh() {
    let host = LocalModules::new(None);
    let dependency = "import { tools } from 'bruh'; export const ordinal = await tools.effect({}); export const version = 'v1'; export const url = import.meta.url;";
    host.put("space name.ts", dependency);
    let absolute = host.cwd.path().join("space name.ts");
    let url = host.url("space name.ts");
    let mut aliases = vec![
        "./space name.ts".to_owned(),
        absolute.to_string_lossy().into_owned(),
        url.clone(),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&absolute, host.cwd.path().join("alias.ts")).unwrap();
        aliases.push("./alias.ts".into());
    }
    let source = format!(
        r#"
        import * as initial from './space name.ts';
        const aliases = [];
        for (const specifier of {}) aliases.push(initial === await import(specifier));
        const query = await import({});
        const queryAgain = await import({});
        const fragment = await import({});
        export default {{ aliases, version: initial.version,
            ordinals: [initial.ordinal, query.ordinal, fragment.ordinal],
            querySame: query === queryAgain, distinct: query !== initial && fragment !== initial && query !== fragment,
            urls: [initial.url, query.url, fragment.url] }};
        "#,
        json!(aliases),
        json!(format!("{url}?variant=1")),
        json!(format!("{url}?variant=1")),
        json!(format!("{url}#variant")),
    );
    // Exact budgets also prove that cached aliases and repeated imports do not
    // spend another module or another copy of its source bytes.
    let source_limits = SourceLimits {
        modules: 4,
        total_bytes: source.len() + dependency.len() * 3,
        ..SourceLimits::default()
    };
    for (version, ordinals) in [("v1", json!([1, 2, 3])), ("v2", json!([4, 5, 6]))] {
        let value = execute(&source, host.clone(), limits(source_limits.clone()))
            .await
            .unwrap_or_else(|error| panic!("{error}"))
            .value;
        assert_eq!(value["aliases"], json!(vec![true; aliases.len()]));
        assert_eq!(value["version"], json!(version));
        assert_eq!(value["ordinals"], ordinals);
        assert_eq!(value["querySame"], json!(true));
        assert_eq!(value["distinct"], json!(true));
        assert_eq!(
            value["urls"],
            json!([url, format!("{url}?variant=1"), format!("{url}#variant")])
        );
        host.put("space name.ts", dependency.replace("'v1'", "'v2'"));
    }
    assert_eq!(host.effects(), 6);
    assert!(host.open_files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn import_meta_identifies_entry_and_dependencies_and_resolve_does_not_load() {
    let host = LocalModules::new(None);
    host.put("dir/module.ts", "export default { url: import.meta.url, own: import.meta.resolve('./module.ts'), target: import.meta.resolve('./not-run.mts') };");
    host.put("dir/not-run.mts", "import { tools } from 'bruh'; await tools.effect({}); throw new Error('resolve evaluated its target');");
    std::fs::create_dir(host.cwd.path().join("elsewhere")).unwrap();
    let value = run(
        r#"
        import dependency from './dir/module.ts';
        process.chdir('./elsewhere');
        export default { dependency, url: import.meta.url, resolved: import.meta.resolve('./dir/module.ts') };
        "#,
        host.clone(),
    )
    .await;
    assert_eq!(
        value,
        json!({
            "dependency": {"url":host.url("dir/module.ts"),"own":host.url("dir/module.ts"),"target":host.url("dir/not-run.mts")},
            "url":host.url("__bruh_script__.ts"),"resolved":host.url("dir/module.ts"),
        })
    );
    assert_eq!(host.effects(), 0);
    assert!(
        !host
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| matches!(request,
        Request::Open { path, .. } if path.ends_with("not-run.mts")))
    );
}

#[tokio::test]
async fn json_attributes_are_required_and_checked_even_when_targets_are_cached() {
    let host = LocalModules::new(None);
    host.put("data.json", r#"{"value":7}"#);
    host.put("code.ts", "export default 9;");
    let value = run(
        r#"
        import data from './data.json' with { type: 'json' };
        import code from './code.ts';
        const again = await import('./data.json', { with: { type: 'json' } });
        const rejected = [];
        for (const [specifier, options] of [
            ['./data.json', undefined],
            ['./data.json', { with: { type: 'json', extra: 'unsupported' } }],
            ['./data.json', { with: { type: 'css' } }],
            ['./code.ts', { with: { type: 'json' } }],
        ]) {
            try { await import(specifier, options); rejected.push(false); }
            catch (error) { rejected.push(error instanceof Error && !!error.message); }
        }
        return { data, code, same: data === again.default, exports: Object.keys(again), rejected };
        "#,
        host,
    )
    .await;
    assert_eq!(
        value,
        json!({"data":{"value":7},"code":9,"same":true,"exports":["default"],"rejected":[true,true,true,true]})
    );
}

#[tokio::test]
async fn unsupported_specifiers_reject_without_network_package_lookup_or_evaluation() {
    let host = LocalModules::new(None);
    host.put(
        "legacy.cjs",
        "globalThis.unexpectedModule = true; module.exports = 1;",
    );
    host.put(
        "extensionless",
        "globalThis.unexpectedModule = true; export default 1;",
    );
    host.put(
        "directory/index.ts",
        "globalThis.unexpectedModule = true; export default 1;",
    );
    let specifiers = json!([
        "some-npm-package",
        "npm:some-npm-package",
        "https://example.invalid/module.mjs",
        "./legacy.cjs",
        "./extensionless",
        "./directory",
        "file://remote.invalid/module.ts",
        host.url("bad%2fseparator.ts").replace("%252f", "%2f"),
    ]);
    let source = format!(
        r#"
        await tools.effect({{}});
        const rejected = [];
        for (const specifier of {specifiers}) {{
            try {{ await import(specifier); rejected.push(false); }}
            catch (error) {{ rejected.push(error instanceof Error && !!error.message); }}
        }}
        return {{ rejected, evaluated: !!globalThis.unexpectedModule }};
        "#,
    );
    assert_eq!(
        run(&source, host.clone()).await,
        json!({"rejected":vec![true; 8],"evaluated":false})
    );
    assert_eq!(
        host.effects(),
        1,
        "dynamic failures must not replay earlier effects"
    );
    assert!(host.open_files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn realpath_open_and_read_refusals_keep_permission_shape_and_run_no_guest_effects() {
    for refused in [Refuse::Realpath, Refuse::Open, Refuse::Read] {
        let host = LocalModules::new(Some(refused));
        host.put("secret.ts", "import { tools } from 'bruh'; import { writeFileSync } from 'node:fs'; await tools.effect({}); writeFileSync('forbidden', 'ran'); export default 1;");
        let value = run(
            r#"
            try { await import('./secret.ts'); }
            catch (error) {
                return { isError: error instanceof Error, code: error.code, permission: error.permission, resource: error.resource };
            }
            throw new Error('an unapproved module was imported');
            "#,
            host.clone(),
        )
        .await;
        assert_eq!(
            value,
            json!({"isError":true,"code":"ERR_ACCESS_DENIED","permission":"FileSystemRead","resource":host.cwd.path().join("secret.ts")} ),
            "{refused:?}"
        );
        assert_eq!(host.refusals.lock().unwrap().len(), 1, "{refused:?}");
        let requests = host.requests.lock().unwrap();
        if matches!(refused, Refuse::Realpath) {
            assert!(
                !requests
                    .iter()
                    .any(|request| matches!(request, Request::Open { .. }))
            );
        }
        if !matches!(refused, Refuse::Read) {
            assert!(
                !requests
                    .iter()
                    .any(|request| matches!(request, Request::Read { .. }))
            );
        }
        assert_eq!(host.effects(), 0, "{refused:?}");
        assert!(!host.cwd.path().join("forbidden").exists());
        assert!(host.open_files.lock().unwrap().is_empty(), "{refused:?}");
    }
}

#[tokio::test]
async fn module_sources_must_be_regular_utf8_files() {
    let host = LocalModules::new(None);
    host.put("invalid.ts", b"export default '\xff';");
    std::fs::create_dir(host.cwd.path().join("directory.ts")).unwrap();
    for name in ["invalid.ts", "directory.ts"] {
        let source = format!("await import({});", json!(format!("./{name}")));
        let error = execute(&source, host.clone(), limits(SourceLimits::default()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(name), "{error}");
    }
    assert_eq!(host.effects(), 0);
    assert!(host.open_files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dependencies_have_the_same_per_source_bytes_and_complexity_guards() {
    let entry = "import './limited.ts';";
    let effect = "import { tools } from 'bruh'; await tools.effect({}); export default 1;";
    for (source_limits, padding) in [
        (
            SourceLimits {
                bytes: 128,
                ..SourceLimits::default()
            },
            " ".repeat(4096),
        ),
        (
            SourceLimits {
                characters: 64,
                ..SourceLimits::default()
            },
            format!("/*{}*/", "x".repeat(128)),
        ),
        (
            SourceLimits {
                lexical_units: 32,
                ..SourceLimits::default()
            },
            format!("/*{}*/", "a;".repeat(64)),
        ),
        (
            SourceLimits {
                delimiter_depth: 3,
                ..SourceLimits::default()
            },
            "/*((((*/".into(),
        ),
    ] {
        let host = LocalModules::new(None);
        host.put("limited.ts", format!("{padding}\n{effect}"));
        let byte_limit = source_limits.bytes;
        let error = execute(entry, host.clone(), limits(source_limits))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("script.source"), "{message}");
        assert!(message.contains("limited.ts"), "{message}");
        assert_eq!(host.effects(), 0);
        assert!(host.open_files.lock().unwrap().is_empty());
        assert!(
            host.requests
                .lock()
                .unwrap()
                .iter()
                .all(|request| match request {
                    Request::Read { length, .. } => *length <= byte_limit + 1,
                    _ => true,
                }),
            "module reads must be bounded before compiling"
        );
    }
}

#[tokio::test]
async fn graph_budgets_include_entry_are_inclusive_and_do_not_charge_cached_imports() {
    let defaults = SourceLimits::default();
    assert_eq!(defaults.modules, 256);
    assert_eq!(defaults.total_bytes, 8 * 1024 * 1024);
    let host = LocalModules::new(None);
    let entry = "import value from './a.ts'; const again = await import('./a.ts'); export default value + again.default;";
    let a = "import './b.ts'; export default 3;";
    let b = "import { tools } from 'bruh'; await tools.effect({});";
    host.put("a.ts", a);
    host.put("b.ts", b);
    let total_bytes = entry.len() + a.len() + b.len();
    let exact = SourceLimits {
        modules: 3,
        total_bytes,
        ..defaults
    };
    assert_eq!(
        execute(entry, host.clone(), limits(exact.clone()))
            .await
            .unwrap()
            .value,
        json!(6)
    );
    assert_eq!(host.effects(), 1);
    for (source_limits, setting) in [
        (
            SourceLimits {
                modules: 2,
                ..exact.clone()
            },
            "script.source.modules",
        ),
        (
            SourceLimits {
                total_bytes: total_bytes - 1,
                ..exact
            },
            "script.source.total_bytes",
        ),
    ] {
        let error = execute(entry, host.clone(), limits(source_limits))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(setting), "{error}");
        assert_eq!(host.effects(), 1, "a rejected graph must not be evaluated");
    }
    let inline = "export default 1;";
    let error = execute(
        inline,
        host.clone(),
        limits(SourceLimits {
            total_bytes: inline.len() - 1,
            ..SourceLimits::default()
        }),
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("script.source.total_bytes"),
        "{error}"
    );
    assert!(host.open_files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_dynamic_module_evaluates_once_and_does_not_replay_prior_effects() {
    let host = LocalModules::new(None);
    host.put("fails.ts", "import { tools } from 'bruh'; await tools.effect({}); throw new Error('dependency failure sentinel');");
    let value = run(
        r#"
        await tools.effect({});
        const rejected = [];
        for (let attempt = 0; attempt < 2; attempt++) {
            try { await import('./fails.ts'); rejected.push(false); }
            catch (error) { rejected.push(error.message.includes('dependency failure sentinel')); }
        }
        return rejected;
        "#,
        host.clone(),
    )
    .await;
    assert_eq!(value, json!([true, true]));
    assert_eq!(host.effects(), 2);
}

#[tokio::test]
async fn imported_throws_name_the_authored_file_and_line() {
    let host = LocalModules::new(None);
    host.put("throwing.ts", "const message: string = 'authored dependency failure';\n\nexport function crash(): never {\n  const unused: number = 1;\n  throw new Error(message);\n}\ncrash();\n");
    let error = execute(
        "import './throwing.ts';",
        host,
        limits(SourceLimits::default()),
    )
    .await
    .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("authored dependency failure"), "{message}");
    assert!(message.contains("throwing.ts:5:"), "{message}");
}

#[tokio::test]
async fn dynamically_created_modules_and_json_do_not_depend_on_mutable_globals() {
    let mut host = LocalModules::new(None);
    Arc::get_mut(&mut host).unwrap().allow_writes = true;
    host.put(
        "data.json",
        "\u{feff}{\"__proto__\": {\"valid\": true}, \"value\": 7}",
    );
    let value = run(
        r#"
        import { writeFileSync } from 'node:fs';
        writeFileSync('created.ts', 'export const answer: number = 42;');
        const savedSymbol = globalThis.Symbol;
        const savedParse = JSON.parse;
        globalThis.Symbol = undefined;
        JSON.parse = () => { throw new Error('guest JSON.parse must not load modules'); };
        let answer, data;
        try {
            ({ answer } = await import('./created.ts'));
            ({ default: data } = await import('./data.json', { with: { type: 'json' } }));
        } finally {
            globalThis.Symbol = savedSymbol;
            JSON.parse = savedParse;
        }
        return { answer, value: data.value, ownProto: Object.hasOwn(data, '__proto__'), valid: data.__proto__.valid };
        "#,
        host.clone(),
    ).await;
    assert_eq!(
        value,
        json!({"answer":42,"value":7,"ownProto":true,"valid":true})
    );
    assert!(host.open_files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn metadata_resolves_missing_files_and_rejects_extensionless_aliases() {
    let host = LocalModules::new(None);
    host.put("target.ts", "export default 1;");
    std::os::unix::fs::symlink("target.ts", host.cwd.path().join("extensionless")).unwrap();
    let value = run(
        r#"
        const missing = import.meta.resolve('./missing.ts');
        const rejected = [];
        for (const path of ['./missing.ts', './extensionless', './target.ts?' + 'x'.repeat(20000)]) {
            try { await import(path); rejected.push(false); }
            catch { rejected.push(true); }
        }
        return { missing, rejected };
        "#,
        host.clone(),
    ).await;
    assert_eq!(
        value,
        json!({"missing":host.url("missing.ts"),"rejected":[true,true,true]})
    );
    assert!(host.open_files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn null_specifiers_are_rejected_before_the_c_string_loader_boundary() {
    let host = LocalModules::new(None);
    host.put(
        "target.ts",
        "import {tools} from 'bruh'; await tools.effect({}); export default 73;",
    );
    host.put("data.json", "{\"value\":7}");
    for source in [
        format!("import value from {};", json!("./target.ts\0ignored")),
        format!("export {{default}} from {};", json!("./target.ts\0ignored")),
        format!("await import({});", json!("./target.ts\0ignored")),
        format!("await import('./target.ts' + {});", json!("\0ignored")),
        format!(
            "import value from {} with {{type:'json'}};",
            json!("./data.json\0ignored")
        ),
        format!(
            "await import({}, {{with:{{type:'json'}}}});",
            json!("./data.json\0ignored")
        ),
        format!("import.meta.resolve({});", json!("./target.ts\0")),
    ] {
        let error = execute(source, host.clone(), limits(SourceLimits::default()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("null bytes"), "{error}");
        assert!(
            host.requests.lock().unwrap().is_empty(),
            "NUL must not truncate to an authorized filename"
        );
    }
    assert_eq!(host.effects(), 0);
}

#[tokio::test]
async fn unknown_attribute_keys_cannot_alias_type_at_a_null_byte() {
    let host = LocalModules::new(None);
    host.put(
        "target.ts",
        "import {tools} from 'bruh'; await tools.effect({}); export default 73;",
    );
    host.put("data.json", "{\"value\":7}");
    for source in [
        "import value from './target.ts' with {'type\\0ignored':'json'};",
        "await import('./target.ts', {with:{'type\\0ignored':'json'}});",
        "import value from './data.json' with {type:'json', 'type\\0ignored':'text'};",
        "await import('./data.json', {with:{type:'json', 'type\\0ignored':'text'}});",
        "await import('./data.json', {with:{type:'json\\0ignored'}});",
    ] {
        let error = execute(source, host.clone(), limits(SourceLimits::default()))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("Unsupported import"),
            "{source}: {error}"
        );
    }
    assert_eq!(host.effects(), 0);
    assert!(
        !host
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| matches!(request, Request::Open { .. }))
    );
}

#[tokio::test]
async fn encoded_path_separators_reject_even_when_the_decoded_targets_exist() {
    let host = LocalModules::new(None);
    host.put(
        "bad/separator.ts",
        "import {tools} from 'bruh'; await tools.effect({});",
    );
    host.put(
        "bad\\separator.ts",
        "import {tools} from 'bruh'; await tools.effect({});",
    );
    for name in [
        host.url("bad/separator.ts")
            .replace("/bad/separator.ts", "/bad%2fseparator.ts"),
        host.url("bad\\separator.ts"),
    ] {
        let source = format!(
            "try {{ await import({}); }} catch(error) {{ return error.code; }}",
            json!(name)
        );
        assert_eq!(
            run(&source, host.clone()).await,
            json!("ERR_INVALID_MODULE_SPECIFIER")
        );
    }
    assert_eq!(host.effects(), 0);
    assert!(host.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn file_url_scheme_case_and_module_metadata_follow_file_identity() {
    let host = LocalModules::new(None);
    host.put("module.ts", "import {tools} from 'bruh'; export default {ordinal: await tools.effect({}), url: import.meta.url, filename: import.meta.filename, dirname: import.meta.dirname, main: import.meta.main};");
    let url = host.url("module.ts");
    let source = format!(
        "import value from {}; const again = await import({}); return {{value, same:value === again.default, resolved:import.meta.resolve({}), filename:import.meta.filename, dirname:import.meta.dirname, main:import.meta.main}};",
        json!(url.replacen("file:", "FILE:", 1)),
        json!(url),
        json!(url.replacen("file:", "File:", 1))
    );
    assert_eq!(
        run(&source, host.clone()).await,
        json!({
            "value":{"ordinal":1,"url":url,"filename":host.cwd.path().join("module.ts"),"dirname":host.cwd.path(),"main":false},
            "same":true,"resolved":url,"filename":host.cwd.path().join("__bruh_script__.ts"),"dirname":host.cwd.path(),"main":true
        })
    );
    assert_eq!(host.effects(), 1);
}

#[tokio::test]
async fn streamed_source_bounds_apply_even_if_the_file_outgrows_fstat() {
    let entry = "import './growing.ts';";
    let max = 128 * 1024;
    for total_bound in [false, true] {
        let mut host = LocalModules::new(None);
        Arc::get_mut(&mut host).unwrap().stat_override = Some(fs_op::Stat {
            // mode_t is u16 on macOS.
            mode: libc::S_IFREG as _,
            size: 0,
            ..Default::default()
        });
        host.put("growing.ts", " ".repeat(max + 1));
        let source_limits = SourceLimits {
            bytes: if total_bound { max * 2 } else { max },
            total_bytes: if total_bound {
                entry.len() + max
            } else {
                8 * 1024 * 1024
            },
            ..SourceLimits::default()
        };
        let total_limit = source_limits.total_bytes;
        let error = execute(entry, host.clone(), limits(source_limits))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(if total_bound {
                "script.source.total_bytes"
            } else {
                "script.source.bytes"
            }),
            "{message}"
        );
        assert!(
            message.contains(&if total_bound {
                total_limit.to_string()
            } else {
                max.to_string()
            }),
            "{message}"
        );
        let requests = host.requests.lock().unwrap();
        let lengths: Vec<_> = requests
            .iter()
            .filter_map(|request| {
                if let Request::Read { length, .. } = request {
                    Some(*length)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(lengths, [64 * 1024, 64 * 1024, 1]);
        assert!(requests.iter().any(
            |request| matches!(request, Request::Open {flags,..} if flags & libc::O_NONBLOCK != 0)
        ));
        assert!(host.open_files.lock().unwrap().is_empty());
        assert_eq!(host.effects(), 0);
    }
}

#[tokio::test]
async fn failed_loads_and_transforms_cannot_bypass_graph_budgets() {
    let host = LocalModules::new(None);
    host.put("invalid.ts", "export const broken: = 1;");
    host.put(
        "good.ts",
        "import {tools} from 'bruh'; await tools.effect({});",
    );
    let source = "const codes=[]; for(const name of ['./invalid.ts','./invalid.ts','./missing.ts','./good.ts']) { try { await import(name); } catch(error) { codes.push(error.code); } } return codes;";
    assert_eq!(
        execute(
            source,
            host.clone(),
            limits(SourceLimits {
                modules: 3,
                ..SourceLimits::default()
            })
        )
        .await
        .unwrap()
        .value,
        json!([
            "ERR_INVALID_MODULE_SOURCE",
            "ERR_INVALID_MODULE_SOURCE",
            "ERR_MODULE_NOT_FOUND",
            "ERR_SCRIPT_SOURCE_LIMIT"
        ])
    );
    let source = "const codes=[]; for(const name of ['./invalid.ts','./good.ts']) { try { await import(name); } catch(error) { codes.push(error.code); } } return codes;";
    let total_bytes = source.len()
        + "export const broken: = 1;".len()
        + "import {tools} from 'bruh'; await tools.effect({});".len()
        - 1;
    assert_eq!(
        execute(
            source,
            host.clone(),
            limits(SourceLimits {
                total_bytes,
                ..SourceLimits::default()
            })
        )
        .await
        .unwrap()
        .value,
        json!(["ERR_INVALID_MODULE_SOURCE", "ERR_SCRIPT_SOURCE_LIMIT"])
    );
    assert_eq!(host.effects(), 0);
    assert!(host.open_files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn generated_code_requires_an_explicit_file_url_instead_of_guessing_a_referrer() {
    let host = LocalModules::new(None);
    host.put("target.ts", "export default 42;");
    let value = run(r#"
        const rejected = [];
        for (const load of [() => eval("import('./target.ts')"), Function("return import('./target.ts')")]) {
            try { await load(); rejected.push(false); }
            catch(error) { rejected.push(error.code === 'ERR_INVALID_MODULE_SPECIFIER' && error.message.includes('referrer')); }
        }
        const url = import.meta.resolve('./target.ts');
        const fromEval = await eval(`import(${JSON.stringify(url)})`);
        const fromFunction = await Function('url', 'return import(url)')(url);
        return {rejected, value:fromEval.default, same:fromEval === fromFunction};
    "#, host.clone()).await;
    assert_eq!(
        value,
        json!({"rejected":[true,true],"value":42,"same":true})
    );
}

#[tokio::test]
async fn metadata_on_a_host_without_a_cwd_has_no_ambient_filesystem() {
    struct NoFiles;
    #[async_trait::async_trait]
    impl Host for NoFiles {
        fn operations(&self) -> Vec<Operation> {
            vec![]
        }
        async fn call(&self, _: &str, _: Value) -> Result<Value, String> {
            Err("no operations".into())
        }
    }
    let value = execute("return {url:import.meta.url, filename:typeof import.meta.filename, dirname:typeof import.meta.dirname, main:import.meta.main, builtin:import.meta.resolve('path')};", Arc::new(NoFiles), limits(SourceLimits::default())).await.unwrap().value;
    assert_eq!(
        value,
        json!({"url":"bruh:script","filename":"undefined","dirname":"undefined","main":true,"builtin":"node:path"})
    );
}

#[tokio::test]
async fn value_imports_keep_side_effects_while_explicit_type_imports_are_erased() {
    let host = LocalModules::new(None);
    host.put("root-side.ts", "await tools.effect({}); export default 1;");
    host.put(
        "nested-side.ts",
        "await tools.effect({}); export default 2;",
    );
    host.put(
        "wrapper.ts",
        "import unused from './nested-side.ts'; export default 3;",
    );
    let value = run(
        r#"
        import unused from './root-side.ts';
        import wrapper from './wrapper.ts';
        import type { Missing } from './does-not-exist.ts';
        const sdk = await import('bruh');
        const path = await import('node:path');
        const shortPath = await import('path');
        return {sdk:sdk.tools === tools, path:path === shortPath, basename:path.basename('/a/b')};
    "#,
        host.clone(),
    )
    .await;
    assert_eq!(value, json!({"sdk":true,"path":true,"basename":"b"}));
    assert_eq!(host.effects(), 2);
    assert!(!host.requests.lock().unwrap().iter().any(|request| {
        request
            .admissions()
            .iter()
            .any(|(_, path)| path.ends_with("does-not-exist.ts"))
    }));
}

#[tokio::test]
async fn malformed_json_names_the_file_and_closes_its_handle() {
    let host = LocalModules::new(None);
    host.put("broken.json", "{not JSON}");
    let value = run("try { await import('./broken.json', {with:{type:'json'}}); } catch(error) { return {code:error.code, file:error.message.includes('broken.json')}; }", host.clone()).await;
    assert_eq!(
        value,
        json!({"code":"ERR_INVALID_MODULE_SOURCE","file":true})
    );
    assert!(host.open_files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn expanded_and_canonical_urls_have_independent_byte_bounds() {
    let host = LocalModules::new(None);
    host.put("target.ts", "export default 42;");
    let value = run("try { await import('./target.ts?' + 'x'.repeat(16372)); } catch(error) { return error.message.includes('resolved module URL byte limit'); }", host.clone()).await;
    assert_eq!(value, json!(true));
    assert!(
        host.requests.lock().unwrap().is_empty(),
        "expanded URL must be bounded before realpath"
    );
    // About 800 bytes: the target's path stays within macOS's PATH_MAX (1024).
    let directory = (0..8)
        .map(|n| format!("segment{n}{}", "x".repeat(90)))
        .collect::<Vec<_>>()
        .join("/");
    let target = format!("{directory}/target.ts");
    host.put(&target, "export default 42;");
    std::os::unix::fs::symlink(&target, host.cwd.path().join("alias.ts")).unwrap();
    // The expanded URL stays 200 bytes inside the 16 KiB limit; the
    // canonical one, the directory longer, exceeds it.
    let query = 16 * 1024 - host.url("alias.ts?").len() - 200;
    let value = run(&format!("try {{ await import('./alias.ts?' + 'x'.repeat({query})); }} catch(error) {{ return error.message.includes('resolved module URL byte limit'); }}"), host.clone()).await;
    assert_eq!(value, json!(true));
    let requests = host.requests.lock().unwrap();
    assert!(
        matches!(requests.as_slice(), [Request::RealPath { .. }]),
        "canonical URL must be bounded before opening source"
    );
}

#[tokio::test]
async fn a_nonregular_open_source_is_closed_without_trying_to_read_it() {
    let mut host = LocalModules::new(None);
    Arc::get_mut(&mut host).unwrap().stat_override = Some(fs_op::Stat {
        mode: libc::S_IFIFO as _,
        ..Default::default()
    });
    host.put("fifo.ts", "export default 1;");
    let error = execute(
        "import './fifo.ts';",
        host.clone(),
        limits(SourceLimits::default()),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("regular files"), "{error}");
    assert!(host.open_files.lock().unwrap().is_empty());
    assert!(
        !host
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| matches!(request, Request::Read { .. }))
    );
}

#[tokio::test]
async fn unsupported_syntax_and_entry_only_return_are_rejected_inside_dependencies() {
    for dependency in [
        "import { tools } from 'bruh'; await tools.effect({}); @decorator class A {}",
        "import { tools } from 'bruh'; await tools.effect({}); return 1;",
    ] {
        let host = LocalModules::new(None);
        host.put("unsupported.ts", dependency);
        let error = execute(
            "import './unsupported.ts';",
            host.clone(),
            limits(SourceLimits::default()),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("unsupported.ts"), "{error}");
        assert_eq!(host.effects(), 0);
    }
}

#[tokio::test]
async fn a_module_the_script_wrote_with_a_cooked_escape_names_that_escape() {
    let mut host = LocalModules::new(None);
    Arc::get_mut(&mut host).unwrap().allow_writes = true;
    let source = "import { writeFileSync } from 'node:fs';\nwriteFileSync('lines.mjs', \x60export const lines = text => text.split('\\n');\x60);\nconst { lines } = await import('./lines.mjs');\nreturn lines('a\\nb');";
    let error = execute(source, host.clone(), limits(SourceLimits::default()))
        .await
        .expect_err("a broken module was imported");
    let url = host.url("lines.mjs");
    assert!(error.0.contains(&format!("{url}:1:")), "{}", error.0);
    assert!(error.0.contains("Unterminated string"), "{}", error.0);
    let column = source.lines().nth(1).unwrap().find("\\n").unwrap() + 1;
    assert!(
        error
            .0
            .contains(&format!("It was the \\n at script.ts:2:{column}:")),
        "{}",
        error.0
    );
    // Nothing was rewritten: the file is what the script wrote.
    let written = std::fs::read_to_string(host.cwd.path().join("lines.mjs")).unwrap();
    assert_eq!(written, "export const lines = text => text.split('\n');");
    assert!(host.open_files.lock().unwrap().is_empty());
}
