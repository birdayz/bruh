//! A script drawn as what it did (RFC 0036 § The terminal): one row per
//! activity group instead of its source and its calls, and the whole trace
//! one key away. Each case runs real scripts in a scratch project and keeps
//! the frames it saw: `BRUH_FRAMES=dir` writes them there to look at.

use crate::harness::{Pty, Session, key};
use std::path::Path;
use std::time::Duration;

/// A small project the scripts explore, fix, test and commit in: a git
/// repository whose `origin` is a bare repository beside it.
pub(crate) fn project() -> std::path::PathBuf {
    let dir = Session::directory();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let lib: String = std::iter::once("pub fn one() -> u32 { 1 }\n".to_string())
        .chain((2..=40).map(|n| format!("// line {n}\n")))
        .collect();
    for (path, text) in [
        ("src/lib.rs", lib.as_str()),
        (
            "src/main.rs",
            "fn main() {\n    println!(\"{}\", demo::one());\n}\n",
        ),
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        ),
        ("README.md", "# demo\n\nA project to explore.\n"),
        (
            "build.sh",
            "echo '   Compiling demo v0.1.0' >&2\necho 'error[E0425]: cannot find value `x` in this scope' >&2\necho ' --> src/lib.rs:3:5' >&2\nexit 101\n",
        ),
        ("Makefile", "test:\n\t@cat test-output.txt; exit 101\n"),
        (
            "test-output.txt",
            "running 3 tests\ntest tests::adds ... ok\ntest tests::subtracts ... ok\ntest tests::one_is_one ... FAILED\n\nfailures:\n\n---- tests::one_is_one stdout ----\nthread 'tests::one_is_one' panicked at src/lib.rs:9:5:\nassertion `left == right` failed\n  left: 2\n right: 1\n\nfailures:\n    tests::one_is_one\n\ntest result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
        ),
    ] {
        std::fs::write(dir.join(path), text).unwrap();
    }
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .env("HOME", dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    let remote = dir.join(".remote.git");
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(&dir, &["init", "-q"]);
    std::fs::write(
        dir.join(".gitignore"),
        ".bruh/\n.remote.git/\nscript.json\n",
    )
    .unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "Start"]);
    git(&dir, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&dir, &["push", "-q", "origin", "main"]);
    // The scripts commit as this identity.
    std::fs::write(
        dir.join(".gitconfig"),
        "[user]\n\tname = Test\n\temail = test@example.com\n",
    )
    .unwrap();
    dir
}

/// The mock script for one root step running `source`, then `done`.
pub(crate) fn one_script(source: &str, done: &str, extra: &[serde_json::Value]) -> String {
    let mut steps = vec![
        serde_json::json!({"calls": [{"id": "s1", "name": "script",
            "args": serde_json::json!({"source": source}).to_string()}]}),
        serde_json::json!({"text": done}),
    ];
    steps.extend(extra.iter().cloned());
    serde_json::json!({"window": 200000, "steps": steps}).to_string()
}

pub(crate) const EXPLORE: &str = "const lib = await read('src/lib.rs', { offset: 1, limit: 20 });\nconst toml = fs.readFileSync('Cargo.toml', 'utf8');\nawait bash`grep -rn 'fn main' src`;\nawait bash`ls src`;\nawait bash`sed -n '1,3p' README.md`;\nawait bash`cat src/main.rs`;\nreturn { lines: toml.split('\\n').length };";

pub(crate) const FIX: &str = "await edit('src/lib.rs', 'pub fn one() -> u32 { 1 }', 'pub fn one() -> u32 { 2 }');\nawait write('src/two.rs', 'pub fn two() -> u32 {\\n    2\\n}\\n');\nconst build = await bash`sh build.sh`;\nconst test = await bash`make test`;\nreturn { build: build.exitCode, test: test.exitCode };";

pub(crate) const COMMIT: &str = "await write('NOTES.md', '# Notes\\n\\nKeep the panel open.\\n');\nawait bash`git add -A && git commit -m 'Keep the settings panel open'`;\nawait bash`git push origin main`;\nreturn 'pushed';";

pub(crate) const AGENTS: &str = "await agents.spawn({ name: 'helper', task: 'report' });\nawait agents.send({ to: 'helper', message: 'include the follow-up' });\nfor (let i = 0; i < 3; i++) await tools.call('sleep', { ms: 5 });\nreturn 'delegated';";

pub(crate) const SWEEP: &str = "for (let i = 0; i < 150; i++) await read('src/lib.rs', { offset: i % 40 + 1, limit: 1 });\nfor (let i = 0; i < 49; i++) await bash`printf ${String(i)}`;\nawait read('missing.txt').catch(() => null);\nreturn 'swept';";

/// Run `script` to `done` and return what scrolled by, plain and styled.
fn run(script: &str, done: &str) -> (Pty, String, String) {
    run_in(Session::new(script), done)
}

/// [`run`] for a session set up as given.
fn run_in(session: Session, done: &str) -> (Pty, String, String) {
    let mut pty = session.size(110, 50).start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_within(Duration::from_secs(60), |vt| {
        vt.transcript().iter().any(|row| row.contains(done))
    });
    pty.settle();
    let plain = pty.vt.transcript().join("\n");
    let styled = pty.vt.styled_transcript().join("\n");
    (pty, plain, styled)
}

/// `frame` holds `rows` in this order, and nothing of the script's source.
fn rows_in_order(frame: &str, rows: &[&str]) {
    let mut at = 0;
    for row in rows {
        let found = frame[at..]
            .find(row)
            .unwrap_or_else(|| panic!("missing {row:?} after byte {at}:\n{frame}"));
        at += found + row.len();
    }
    let start = frame.find("> go").unwrap_or(0);
    let rest = &frame[start..];
    let end = ["BRUH · ", "── "]
        .iter()
        .filter_map(|marker| rest.find(marker))
        .min()
        .unwrap_or(rest.len());
    let script = &rest[..end];
    assert!(
        !script.contains(" │ "),
        "no source in the transcript:\n{frame}"
    );
}

/// Keep a frame for a human to look at when `BRUH_FRAMES` says where.
fn keep(name: &str, frame: &str) {
    println!("--- {name} ---\n{frame}");
    if let Some(dir) = std::env::var_os("BRUH_FRAMES") {
        let dir = Path::new(&dir);
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{name}.txt")), frame).unwrap();
    }
}

fn script_rows(plain: &str) -> String {
    let start = plain.find("> go").unwrap_or(0);
    plain[start..].to_string()
}

#[test]
fn an_exploring_script_is_its_explored_row() {
    project();
    let (_pty, plain, styled) = run(&one_script(EXPLORE, "Explored it.", &[]), "Explored it.");
    keep("explore", &script_rows(&plain));
    keep("explore.styled", &styled);
    rows_in_order(
        &plain,
        &[
            "script · 10 calls",
            "    Explored  4 files, 1 search, 1 listing",
            "              Read   src/lib.rs:1-20",
            "                     Cargo.toml",
            "              Search fn main in src",
            "              List   src",
            "              … 2 more actions",
            "  ⎿ Returned { \"lines\": 4 }",
        ],
    );
    // Ranges take the scheme's number colour, patterns its string colour.
    let styled_after = |text: &str| {
        let at = styled
            .find(text)
            .unwrap_or_else(|| panic!("no {text}: {styled}"));
        styled[..at].ends_with('⟧')
    };
    assert!(styled_after(":1-20"), "{styled}");
    assert!(styled_after("fn main"), "{styled}");
}

#[test]
fn a_fix_that_fails_its_tests_keeps_the_failures_in_view() {
    project();
    let (mut pty, plain, styled) = run(&one_script(FIX, "Fixed it.", &[]), "Fixed it.");
    keep("fix", &script_rows(&plain));
    keep("fix.styled", &styled);
    rows_in_order(
        &plain,
        &[
            "script · 4 calls",
            "    Edited    2 files +5 -1",
            "  ✘ Ran       sh build.sh · exit 101",
            "              error[E0425]: cannot find value `x` in this scope",
            "  ✘ Tested    cargo test · 2 passed, 1 failed",
            "              tests::one_is_one · assertion `left == right` failed",
            "✎ src/lib.rs +1 -1",
            "pub fn one() -> u32 { 2 }",
            "✎ src/two.rs +4 -0",
            "⎿ Returned { \"build\": 101, \"test\": 2 }",
        ],
    );
    pty.send(key::CTRL_O);
    pty.until(|vt| vt.screen().contains("Script detail"));
    keep("fix.detail", &pty.vt.screen());
    for expected in [
        "Source",
        "1 │ await edit('src/lib.rs'",
        "What it did · 4 calls",
        "arguments",
        "\"path\": \"src/lib.rs\"",
    ] {
        assert!(pty.vt.screen().contains(expected), "missing {expected}");
    }
}

#[test]
fn a_commit_and_a_push_are_their_rows() {
    project();
    let (_pty, plain, styled) = run(&one_script(COMMIT, "Committed it.", &[]), "Committed it.");
    keep("commit", &script_rows(&plain));
    keep("commit.styled", &styled);
    rows_in_order(
        &plain,
        &[
            "script · 3 calls",
            "    Edited    NOTES.md +4 -0",
            "    Committed ",
            " Keep the settings panel open",
            "    Pushed    1 commit to origin/main ",
            "⎿ Returned pushed",
        ],
    );
}

#[test]
fn messages_spawns_and_tool_calls_are_their_rows() {
    project();
    let child = [
        serde_json::json!({"agent": "helper", "text": "Child done."}),
        serde_json::json!({"agent": "helper", "text": "Child done again."}),
    ];
    let (_pty, plain, styled) = run(
        &one_script(AGENTS, "Delegated it.", &child),
        "Delegated it.",
    );
    keep("agents", &script_rows(&plain));
    keep("agents.styled", &styled);
    rows_in_order(
        &plain,
        &[
            "script · 5 calls",
            "    Spawned   helper",
            "    Messaged  helper",
            "    Called    sleep ×3",
            "⎿ Returned delegated",
        ],
    );
}

#[test]
fn a_two_hundred_call_sweep_is_a_few_rows_counted_whole() {
    project();
    // Saved, so its calls are logged beside its journal.
    let (mut pty, plain, styled) = run_in(
        Session::new(&one_script(SWEEP, "Swept it.", &[])).session(),
        "Swept it.",
    );
    keep("sweep", &script_rows(&plain));
    keep("sweep.styled", &styled);
    rows_in_order(
        &plain,
        &[
            "script · 200 calls",
            "  ✘ Explored  2 files · 1 failed",
            "              Read src/lib.rs:1-40",
            "                   missing.txt",
            "    Ran       49 commands",
            "              … 45 more commands",
            "⎿ Returned swept",
        ],
    );
    // The whole trace: the source first, then every call, those past the
    // itemized prefix paged in from the call log.
    pty.send(key::CTRL_O);
    pty.until(|vt| vt.screen().contains("Script detail"));
    keep("sweep.detail", &pty.vt.screen());
    pty.send(b"m");
    // Every call is in once nothing is left to load.
    pty.until(|vt| !vt.screen().contains("more calls"));
    pty.send(b"G");
    pty.until(|vt| vt.screen().contains("· #200"));
    keep("sweep.detail.end", &pty.vt.screen());
    // The failed read is the last call, its duration whatever it took.
    let screen = pty.vt.screen();
    let last = screen
        .lines()
        .find(|row| row.contains("read missing.txt · #200"))
        .unwrap_or_else(|| panic!("{screen}"));
    assert!(last.trim_start().starts_with('✘'), "{screen}");
    pty.send(key::ESC);
    pty.until(|vt| vt.prompt().is_some() && !vt.screen().contains("Script detail"));
    assert_eq!(pty.vt.transcript().join("\n"), plain);
}
