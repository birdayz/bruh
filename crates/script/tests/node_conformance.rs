//! Differential conformance: each `conformance/*.mjs` snippet runs in bruh's
//! runtime and must print exactly what real Node printed for it
//! (`conformance/*.out`, recorded by `just node-conformance-record`). Node is
//! not needed to run the tests. A snippet listed in
//! `conformance/expected-failures.txt` must still differ: when it starts to
//! match, the test fails until the line is removed, so the list only shrinks
//! on purpose.
//!
//! Its own test binary: the interpreter admissions are process-wide, and
//! timing in a snippet must not depend on unrelated tests holding them.
use std::collections::BTreeMap;
use std::path::Path;

fn dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance")
}

/// `name: reason` lines; `#` starts a comment. The recordings are node's on
/// Linux: `expected-failures.<os>.txt` adds, for another system, the snippets
/// that print what differs there (as node there would).
fn expected_failures() -> BTreeMap<String, String> {
    let read = |name: String| std::fs::read_to_string(dir().join(name)).unwrap_or_default();
    let text = read("expected-failures.txt".into())
        + "\n"
        + &read(format!("expected-failures.{}.txt", std::env::consts::OS));
    text.lines()
        .map(|line| line.split('#').next().unwrap().trim())
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, reason) = line.split_once(':').unwrap_or((line, ""));
            (name.trim().to_owned(), reason.trim().to_owned())
        })
        .collect()
}

/// What the snippet prints in bruh, in the recording's format: stdout lines,
/// then `[exit N]`.
async fn run(source: String) -> String {
    let host: std::sync::Arc<dyn bruh_script::Host> = std::sync::Arc::new(NoTools::default());
    let logs = bruh_script::Logs::default();
    let limits = bruh_script::Limits {
        wall_time: std::time::Duration::from_secs(30),
        ..bruh_script::Limits::default()
    };
    let status = match bruh_script::execute_logged(source, host, limits, logs.clone()).await {
        Ok(_) => 0,
        Err(error) => {
            logs.lock().unwrap().push(format!("<bruh: {error}>"));
            1
        }
    };
    let mut out = logs.lock().unwrap().join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&format!("[exit {status}]\n"));
    out
}

/// No tools; this computer's filesystem, admitted for reading and writing,
/// relative to the conformance directory (where the recording ran node).
#[derive(Default)]
struct NoTools {
    files: bruh_core::fs_op::Files,
}
#[async_trait::async_trait]
impl bruh_script::Host for NoTools {
    fn operations(&self) -> Vec<bruh_script::Operation> {
        Vec::new()
    }
    async fn call(&self, name: &str, _: serde_json::Value) -> Result<serde_json::Value, String> {
        Err(format!("no tool {name}"))
    }
    async fn fs(
        &self,
        request: bruh_core::fs_op::Request,
    ) -> Result<bruh_core::fs_op::Response, bruh_core::fs_op::Error> {
        let files = self.files.clone();
        tokio::task::spawn_blocking(move || bruh_core::fs_op::run_local(request, &dir(), &files))
            .await
            .unwrap()
    }
    async fn watch(
        &self,
        path: std::path::PathBuf,
    ) -> Result<bruh_core::fs_op::Watch, bruh_core::fs_op::Error> {
        bruh_core::fs_op::watch_local(&path, &dir())
    }
    fn cwd(&self) -> Option<std::path::PathBuf> {
        Some(dir())
    }
    /// Child processes run locally in the conformance directory, admitted
    /// as an ungated bash would be.
    async fn process(
        &self,
        _: &str,
        request: bruh_core::process_run::Request,
    ) -> Result<bruh_core::process_run::Output, String> {
        Ok(bruh_core::process_run::run(request, &dir(), None).await)
    }
    async fn spawn(
        &self,
        _: &str,
        request: bruh_core::process_run::Request,
        pipes: bruh_core::process_run::Pipes,
    ) -> Result<Result<bruh_core::process_run::Spawned, i32>, String> {
        Ok(bruh_core::process_run::spawn(&request, pipes, &dir(), None))
    }
}

/// The first differing line, with context, for a failure message.
fn difference(expected: &str, actual: &str) -> String {
    let (expected, actual): (Vec<_>, Vec<_>) =
        (expected.lines().collect(), actual.lines().collect());
    let at = expected
        .iter()
        .zip(&actual)
        .position(|(e, a)| e != a)
        .unwrap_or(expected.len().min(actual.len()));
    let failure = actual
        .iter()
        .position(|line| line.starts_with("<bruh: "))
        .map(|from| {
            format!(
                "\n  bruh failed: {}",
                actual[from..actual.len().min(from + 6)].join("\n    ")
            )
        })
        .unwrap_or_default();
    format!(
        "first difference at line {}:\n  node: {:?}\n  bruh: {:?}{failure}",
        at + 1,
        expected.get(at).copied().unwrap_or("<end>"),
        actual.get(at).copied().unwrap_or("<end>")
    )
}

/// What bruh prints for one snippet, to compare by hand:
/// `SNIPPET=timers cargo test -p bruh-script --test node_conformance show -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "development aid"]
async fn show() {
    let name = std::env::var("SNIPPET").unwrap_or_default();
    let source = std::fs::read_to_string(dir().join(format!("{name}.mjs")))
        .expect("SNIPPET names a snippet");
    print!("{}", run(source).await);
}

#[tokio::test]
async fn bruh_prints_what_node_prints() {
    let expected_failures = expected_failures();
    let mut snippets: Vec<_> = std::fs::read_dir(dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "mjs"))
        .collect();
    snippets.sort();
    assert!(!snippets.is_empty());
    let mut problems = Vec::new();
    let mut report = Vec::new();
    for path in &snippets {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let recorded = std::fs::read_to_string(path.with_extension("out"))
            .unwrap_or_else(|_| panic!("{name}: no recording; run `just node-conformance-record`"));
        let actual = run(std::fs::read_to_string(path).unwrap()).await;
        // `NODE_CONFORMANCE_ACTUAL=<dir>` keeps what bruh printed, to diff whole.
        if let Some(out) = std::env::var_os("NODE_CONFORMANCE_ACTUAL") {
            std::fs::write(Path::new(&out).join(format!("{name}.out")), &actual).unwrap();
        }
        let matches = actual == recorded;
        report.push(format!(
            "{name}: {}",
            if matches { "same as node" } else { "differs" }
        ));
        match (matches, expected_failures.get(&name)) {
            (true, Some(_)) => problems.push(format!(
                "{name} now prints what node prints: remove it from conformance/expected-failures.txt"
            )),
            (false, None) => problems.push(format!("{name}: {}", difference(&recorded, &actual))),
            _ => {}
        }
    }
    for name in expected_failures.keys() {
        if !snippets
            .iter()
            .any(|path| path.file_stem().unwrap().to_string_lossy() == *name)
        {
            problems.push(format!(
                "expected-failures.txt names {name}, which has no snippet"
            ));
        }
    }
    println!("{}", report.join("\n"));
    assert!(problems.is_empty(), "{}", problems.join("\n\n"));
}
