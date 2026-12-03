//! Backend selection through the real CLI. No credentials, network or real homes.
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use bruh_core::session_store::SessionStore;
use bruh_session_store::LocalStore;

fn run(home: &Path, backend: Option<&str>, args: &[&str], input: &str) -> Output {
    let script = home.join("script.json");
    std::fs::write(
        &script,
        r#"{"window":200000,"steps":[{"text":"answer","usage":{"input":10,"output":2}}]}"#,
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-browser",
            "--no-desktop",
            "--no-context-files",
        ])
        .env("HOME", home)
        .env(bruh_core::mock::SCRIPT_ENV, script)
        .current_dir(home);
    if let Some(backend) = backend {
        command.args(["--storage", backend]);
    }
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn success(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The only journal in `home`'s session directory. Session messaging keeps its
/// `.messaging/` state beside the journals, so other entries are not counted.
fn only_journal(home: &Path) -> std::path::PathBuf {
    let journals: Vec<_> = std::fs::read_dir(home.join(".bruh/sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    assert_eq!(journals.len(), 1, "{journals:?}");
    journals.into_iter().next().unwrap()
}

#[test]
fn explicit_jsonl_does_not_create_a_database() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), Some("jsonl"), &[], "hello\n:q\n");
    assert!(success(&output).contains("answer"));
    assert!(!home.path().join(".bruh/state.sqlite").exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--storage jsonl --resume"));
    let path = only_journal(home.path());
    let loaded = bruh_session_store::load(&path).unwrap();
    assert_eq!(loaded.items.len(), 2);
    assert_eq!(loaded.usage.len(), 1);
    assert!(home.path().join(".bruh/scratch").is_dir());
    assert_eq!(
        std::fs::read_dir(home.path().join(".bruh"))
            .unwrap()
            .count(),
        2
    );
}

#[test]
fn sqlite_is_the_default_and_its_resume_hint_keeps_the_selected_backend() {
    for backend in [None, Some("sqlite-jsonl")] {
        let home = tempfile::tempdir().unwrap();
        let output = run(home.path(), backend, &[], "hello\n:name saved\n:q\n");
        assert!(success(&output).contains("session named: saved"));
        assert!(home.path().join(".bruh/state.sqlite").exists());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("--storage sqlite-jsonl --resume")
        );
        let path = only_journal(home.path());
        let store = LocalStore::new(&home.path().join(".bruh")).unwrap();
        assert_eq!(store.load(&path).unwrap().items.len(), 2);
        assert_eq!(store.load(&path).unwrap().usage.len(), 1);
        success(&run(
            home.path(),
            backend,
            &["--resume", path.to_str().unwrap()],
            ":q\n",
        ));
        assert_eq!(
            store.metadata(&path).unwrap().name.as_deref(),
            Some("saved")
        );
    }
}

#[test]
fn backend_switching_resumes_the_same_file_and_preserves_sqlite_names() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".bruh/sessions/shared.jsonl");
    let path_arg = path.to_str().unwrap();
    success(&run(
        home.path(),
        Some("sqlite-jsonl"),
        &["--session", path_arg],
        "hello\n:name retained\n:q\n",
    ));
    let db = home.path().join(".bruh/state.sqlite");
    let database = std::fs::read(&db).unwrap();
    let output = run(
        home.path(),
        Some("jsonl"),
        &["--resume", path_arg],
        ":name not saved\nhello again\n:q\n",
    );
    assert!(success(&output).contains("use --storage sqlite-jsonl"));
    assert_eq!(std::fs::read(&db).unwrap(), database);
    assert!(!home.path().join(".bruh/state.sqlite-wal").exists());
    assert_eq!(bruh_session_store::load(&path).unwrap().items.len(), 4);
    success(&run(
        home.path(),
        Some("sqlite-jsonl"),
        &["--resume", path_arg],
        ":q\n",
    ));
    let store = LocalStore::new(&home.path().join(".bruh")).unwrap();
    assert_eq!(
        store.metadata(&path).unwrap().name.as_deref(),
        Some("retained")
    );
    assert_eq!(store.metadata(&path).unwrap().revision, 1);
    assert_eq!(store.load(&path).unwrap().items.len(), 4);
}

#[test]
fn jsonl_works_with_an_unreadable_or_invalid_sqlite_database_because_it_never_opens_it() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".bruh");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("state.sqlite"), b"deliberately not SQLite").unwrap();
    success(&run(home.path(), Some("jsonl"), &[], ":q\n"));
    assert_eq!(
        std::fs::read(root.join("state.sqlite")).unwrap(),
        b"deliberately not SQLite"
    );
    assert!(
        !run(home.path(), Some("sqlite-jsonl"), &[], ":q\n")
            .status
            .success()
    );
}

#[test]
fn no_session_overrides_either_backend_without_creating_storage() {
    for backend in [None, Some("jsonl"), Some("sqlite-jsonl")] {
        let home = tempfile::tempdir().unwrap();
        let output = run(
            home.path(),
            backend,
            &["--no-session"],
            ":name ignored\nhello\n:q\n",
        );
        assert!(success(&output).contains("no session to name"));
        assert!(!home.path().join(".bruh").exists());
    }
}

#[test]
fn invalid_backend_and_missing_value_fail_before_initializing_any_backend() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), Some("unknown"), &[], "");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("choose jsonl or sqlite-jsonl"));
    let output = run(home.path(), None, &["--storage"], "");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--storage needs a value"));
    assert!(!home.path().join(".bruh").exists());
}

#[test]
fn migration_honors_backend_selection_and_does_not_reenable_historical_runtime_readers() {
    for backend in [None, Some("jsonl"), Some("sqlite-jsonl")] {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".bruh");
        let path = root.join("sessions/old.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = b"{\"kind\":\"meta\",\"version\":1,\"provider\":{\"type\":\"mock\",\"name\":\"default\"},\"model\":\"mock-1\",\"cwd\":\"project\"}\n";
        std::fs::write(&path, original).unwrap();
        // Migration must bypass ordinary configuration/provider initialization.
        std::fs::write(root.join("config.yaml"), b"invalid configuration: [").unwrap();
        success(&run(home.path(), backend, &["storage", "migrate"], ""));
        assert_eq!(
            std::fs::read(path.with_file_name("old.jsonl.v1.bak")).unwrap(),
            original
        );
        assert_eq!(root.join("state.sqlite").exists(), backend != Some("jsonl"));
        assert!(bruh_session_store::load(&path).is_ok());
        success(&run(home.path(), backend, &["storage", "migrate"], ""));
        std::fs::remove_file(root.join("config.yaml")).unwrap();
        let old = root.join("sessions/unconverted.jsonl");
        std::fs::write(&old, original).unwrap();
        let output = run(
            home.path(),
            backend,
            &["--resume", old.to_str().unwrap()],
            "",
        );
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("storage migrate"));
        assert_eq!(std::fs::read(&old).unwrap(), original);
    }
}
