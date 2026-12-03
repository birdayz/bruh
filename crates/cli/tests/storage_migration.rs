//! Offline command and real multi-process storage tests. All homes are temporary.
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use bruh_core::session_store::SessionStore;
use bruh_session_store::LocalStore;

fn legacy(path: &Path) -> Vec<u8> {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes = b"{\"kind\":\"meta\",\"version\":1,\"provider\":{\"type\":\"mock\",\"name\":\"default\"},\"model\":\"mock-1\",\"cwd\":\"project\"}\n{\"kind\":\"item\",\"type\":\"message\",\"role\":\"user\",\"text\":\"keep history\"}\n";
    std::fs::write(path, bytes).unwrap();
    bytes.to_vec()
}

fn migration(home: &Path, selected: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args(["--storage", "sqlite-jsonl", "storage", "migrate"])
        .args(selected)
        .env("HOME", home)
        .current_dir(home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn one_shot_migration_bypasses_configuration_and_browser_startup_and_is_repeatable() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".bruh");
    let path = root.join("sessions/old.jsonl");
    let original = legacy(&path);
    std::fs::write(root.join("config.yaml"), "this is not valid config: [").unwrap();
    std::fs::create_dir_all(root.join("firefox")).unwrap();
    std::fs::write(root.join("firefox/cookies.sqlite"), b"do not move me").unwrap();
    let output = migration(home.path(), &[]);
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("migrated:"));
    assert_eq!(
        std::fs::read(path.with_file_name("old.jsonl.v1.bak")).unwrap(),
        original
    );
    assert!(root.join("firefox/cookies.sqlite").exists());
    assert!(!root.join("browser").exists());
    let bytes = std::fs::read(&path).unwrap();
    let output = migration(home.path(), &[]);
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("already current:"));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let store = LocalStore::new(&root).unwrap();
    assert_eq!(
        store.load(&path).unwrap().items,
        [bruh_core::Item::user("keep history")]
    );
}

#[test]
fn explicit_selection_leaves_other_journals_alone() {
    let home = tempfile::tempdir().unwrap();
    let default = home.path().join(".bruh/sessions/other.jsonl");
    let external = home.path().join("external.jsonl");
    let other = legacy(&default);
    legacy(&external);
    success(&migration(home.path(), &[&external]));
    assert_eq!(std::fs::read(&default).unwrap(), other);
    assert!(!default.with_file_name("other.jsonl.v1.bak").exists());
    let store = LocalStore::new(&home.path().join(".bruh")).unwrap();
    assert!(store.load(&external).is_ok());
    assert!(store.load(&default).is_err());
}

#[test]
fn command_exits_unsuccessfully_for_partial_failure_but_keeps_successful_conversions() {
    let home = tempfile::tempdir().unwrap();
    let good = home.path().join(".bruh/sessions/good.jsonl");
    let bad = good.with_file_name("bad.jsonl");
    legacy(&good);
    let bytes = b"{\"version\":99}\n";
    std::fs::write(&bad, bytes).unwrap();
    let output = migration(home.path(), &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("1 journal(s) could not be migrated"));
    assert!(bruh_session_store::load(&good).is_ok());
    assert_eq!(std::fs::read(&bad).unwrap(), bytes);
}

fn worker_command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .args([
            "--plain",
            "--provider",
            "mock/default",
            "--no-browser",
            "--no-desktop",
            "--no-context-files",
        ])
        .args(["--storage", "sqlite-jsonl"])
        .env("HOME", home)
        .env(bruh_core::mock::SCRIPT_ENV, home.join("script.json"))
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[test]
fn ordinary_read_only_resume_refuses_historical_format_without_creating_a_database() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("old.jsonl");
    let original = legacy(&path);
    std::fs::write(
        home.path().join("script.json"),
        r#"{"window":200000,"steps":[]}"#,
    )
    .unwrap();
    let output = worker_command(home.path())
        .args(["--no-session", "--resume"])
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("storage migrate"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!home.path().join(".bruh/state.sqlite").exists());
    success(&migration(home.path(), &[&path]));
    let output = worker_command(home.path())
        .args(["--no-session", "--resume"])
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    success(&output);
    assert!(String::from_utf8_lossy(&output.stderr).contains("resumed 1 items"));
}

struct Worker(Option<Child>);
impl Worker {
    fn start(home: &Path, path: &Path, name: &str) -> Self {
        let mut child = worker_command(home)
            .arg("--session")
            .arg(path)
            .spawn()
            .unwrap();
        writeln!(child.stdin.as_mut().unwrap(), ":name {name}").unwrap();
        Self(Some(child))
    }
    fn finish(mut self) -> Output {
        let mut child = self.0.take().unwrap();
        drop(child.stdin.take());
        child.wait_with_output().unwrap()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_names(store: &LocalStore, paths: &[PathBuf]) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if paths
            .iter()
            .all(|p| store.metadata(p).is_ok_and(|info| info.name.is_some()))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "workers did not publish their names"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn separate_processes_share_metadata_but_cannot_share_a_session_writer() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("script.json"),
        r#"{"window":200000,"steps":[]}"#,
    )
    .unwrap();
    let a = home.path().join("a.jsonl");
    let b = home.path().join("b.jsonl");
    // Both stay alive at their prompts while the third process tries to migrate.
    let first = Worker::start(home.path(), &a, "alpha");
    let second = Worker::start(home.path(), &b, "beta");
    let store = LocalStore::new(&home.path().join(".bruh")).unwrap();
    wait_for_names(&store, &[a.clone(), b.clone()]);
    assert_eq!(store.metadata(&a).unwrap().name.as_deref(), Some("alpha"));
    assert_eq!(store.metadata(&b).unwrap().name.as_deref(), Some("beta"));
    let before = std::fs::read(&a).unwrap();
    let output = migration(home.path(), &[&a]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("session already has a writer"));
    assert_eq!(std::fs::read(&a).unwrap(), before);
    let output = worker_command(home.path())
        .arg("--resume")
        .arg(&a)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("session already has a writer"));
    success(&first.finish());
    success(&second.finish());
    success(&migration(home.path(), &[&a, &b]));
    assert_eq!(store.metadata(&a).unwrap().revision, 1);
    assert_eq!(store.metadata(&b).unwrap().revision, 1);
}

#[test]
fn mixed_backend_processes_cannot_resume_the_same_active_journal() {
    for (first_backend, second_backend) in [("jsonl", "sqlite-jsonl"), ("sqlite-jsonl", "jsonl")] {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("script.json"),
            r#"{"window":200000,"steps":[]}"#,
        )
        .unwrap();
        let path = home.path().join("shared.jsonl");
        let first = Worker(Some(
            worker_command(home.path())
                .args(["--storage", first_backend, "--session"])
                .arg(&path)
                .spawn()
                .unwrap(),
        ));
        let deadline = Instant::now() + Duration::from_secs(15);
        // The header is written only after the file lease has been acquired.
        while bruh_session_store::load(&path).is_err() {
            assert!(
                Instant::now() < deadline,
                "first backend did not create its journal"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = worker_command(home.path())
            .args(["--storage", second_backend, "--resume"])
            .arg(&path)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("session already has a writer"));
        success(&first.finish());
        let output = worker_command(home.path())
            .args(["--storage", second_backend, "--resume"])
            .arg(&path)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        success(&output);
    }
}
