//! Provider selectors use the complete type/name identity at the CLI boundary.
use std::process::{Command, Stdio};

#[test]
fn provider_flags_reject_unqualified_implementation_names_before_startup() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args(["--provider", "mock", "--plain", "--no-session"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "--provider accepted an unqualified type"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("type/name"), "{stderr}");
    assert!(!home.path().join(".bruh").exists());
}

/// `bruh` in an empty home, with only the variables given.
fn bare(home: &std::path::Path, args: &[&str], variables: &[(&str, &str)]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .envs(variables.iter().copied())
        .current_dir(home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn setup_is_documented_and_only_runs_interactively() {
    let help = Command::new(env!("CARGO_BIN_EXE_bruh"))
        .arg("--help")
        .output()
        .unwrap();
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(help.status.success() && text.contains("--setup") && text.contains(":setup"));
    let home = tempfile::tempdir().unwrap();
    let error = bare(home.path(), &["--setup"], &[]);
    assert!(error.contains("--setup needs a terminal"), "{error}");
    for args in [
        &["--setup", "--plain"][..],
        &["--setup", "-p", "hi"],
        &["--setup", "--prompt-stdin"],
        &["daemon", "--setup"],
    ] {
        let error = bare(home.path(), args, &[]);
        assert!(error.contains("--setup runs the terminal UI"), "{error}");
        assert!(!error.contains("Set up a provider"));
    }
}

#[test]
fn a_run_that_cannot_ask_says_how_to_choose_a_provider() {
    let home = tempfile::tempdir().unwrap();
    for args in [&["-p", "hi"][..], &["--plain"], &["review"]] {
        let set = [("GEMINI_API_KEY", "sk-sentinel")];
        let stderr = bare(home.path(), args, &set);
        let lines: Vec<_> = stderr
            .lines()
            .skip_while(|l| !l.starts_with("Error"))
            .collect();
        assert!(
            lines[0].starts_with("Error: anthropic: no API key"),
            "{stderr}"
        );
        assert_eq!(
            lines[2..5],
            [
                "Run `bruh --setup` in a terminal to set up a provider, or set a key and choose it:",
                "  GEMINI_API_KEY (set)   --provider gemini/default",
                "  ANTHROPIC_API_KEY   --provider anthropic/default",
            ],
            "{stderr}"
        );
        assert!(!stderr.contains("sk-sentinel"), "{stderr}");
    }
}

#[test]
fn stored_keys_that_cannot_be_read_are_reported_and_do_not_stop_bruh() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".bruh/credentials.json");
    std::fs::create_dir(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "sk-sentinel").unwrap();
    let stderr = bare(home.path(), &["-p", "hi"], &[]);
    assert!(
        stderr.contains("stored provider keys are not used"),
        "{stderr}"
    );
    assert!(stderr.contains("anthropic: no API key"), "{stderr}");
    assert!(!stderr.contains("sk-sentinel"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "sk-sentinel");
}

#[test]
fn logout_removes_a_stored_key_whatever_the_configuration_says() {
    let home = tempfile::tempdir().unwrap();
    let bruh = home.path().join(".bruh");
    std::fs::create_dir(&bruh).unwrap();
    // The instance is gone, and another one does not build.
    let config = "version: 1\nproviders: {anthropic: {work: {nonsense: 1}}}\n";
    std::fs::write(bruh.join("config.yaml"), config).unwrap();
    let keys = r#"{"version": 1, "keys": {"anthropic/default": "a", "anthropic/work": "b"}}"#;
    std::fs::write(bruh.join("credentials.json"), keys).unwrap();
    for expected in ["Removed the stored key", "No key is stored"] {
        let output = Command::new(env!("CARGO_BIN_EXE_bruh"))
            .args(["providers", "anthropic/default", "logout"])
            .env_clear()
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(expected), "{stderr}");
    }
    let left = std::fs::read(bruh.join("credentials.json")).unwrap();
    let left: serde_json::Value = serde_json::from_slice(&left).unwrap();
    assert_eq!(left["keys"], serde_json::json!({"anthropic/work": "b"}));
}

fn home_with(providers: serde_json::Value) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".bruh")).unwrap();
    // JSON is a subset of YAML. Reuse the real config loader and invocation.
    std::fs::write(
        home.path().join(".bruh/config.yaml"),
        serde_json::json!({"version": 1, "providers": providers}).to_string(),
    )
    .unwrap();
    home
}

fn run(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .current_dir(home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn error(home: &std::path::Path, args: &[&str]) -> String {
    let output = run(home, args);
    assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
    String::from_utf8(output.stderr).unwrap()
}

const LOGIN_KINDS: &[&str] = &["codex", "claude-code-sdk"];

#[test]
fn login_kinds_have_an_implicit_default_that_a_configured_name_replaces() {
    for kind in LOGIN_KINDS {
        // A registered instance reaches the action, which these kinds lack.
        let (default, work) = (format!("{kind}/default"), format!("{kind}/work"));
        let home = home_with(serde_json::json!({}));
        let err = error(home.path(), &["providers", &default, "logout"]);
        assert!(err.contains("does not support logout"), "{err}");

        let home = home_with(serde_json::json!({*kind: {"work": {}}}));
        let err = error(home.path(), &["providers", &work, "logout"]);
        assert!(err.contains("does not support logout"), "{err}");
        let err = error(home.path(), &["providers", &default, "logout"]);
        assert!(!err.contains("does not support logout"), "{err}");
        assert!(err.contains(&default), "{err}");
    }
}

#[test]
fn invalid_settings_report_the_exact_instance_before_auth() {
    for (kind, settings) in [
        ("codex", serde_json::json!({"unexpected": true})),
        ("claude-code-sdk", serde_json::json!({"unexpected": true})),
        (
            "codex",
            serde_json::json!({"auth_path": "relative/auth.json"}),
        ),
        (
            "codex",
            serde_json::json!({"client": "native", "transport": "websocket"}),
        ),
        (
            "codex",
            serde_json::json!({"base_url": "https://gateway.example", "api_key_command": ["true"]}),
        ),
    ] {
        let home = home_with(serde_json::json!({kind: {"work": settings}}));
        let err = error(
            home.path(),
            &["providers", &format!("{kind}/work"), "login"],
        );
        assert!(err.contains(&format!("providers.{kind}.work")), "{err}");
    }
}

#[test]
fn an_explicit_codex_credential_path_is_not_replaced_by_the_ambient_login() {
    let home = home_with(serde_json::json!({}));
    let path = home.path().join("missing-codex-work.json");
    std::fs::write(
        home.path().join(".bruh/config.yaml"),
        serde_json::json!({"version": 1, "providers": {"codex": {"work": {"auth_path": &path}}}})
            .to_string(),
    )
    .unwrap();
    let err = error(
        home.path(),
        &[
            "--plain",
            "--no-session",
            "--provider",
            "codex/work",
            "-p",
            "unused",
        ],
    );
    assert!(err.contains(path.to_str().unwrap()), "{err}");
    assert!(!path.exists());
}

#[test]
fn sdk_setup_is_discoverable_and_login_stays_with_the_official_cli() {
    let home = home_with(serde_json::json!({"claude-code-sdk": {"work": {}}}));
    let help = run(home.path(), &["providers", "claude-code-sdk/work", "help"]);
    assert!(help.status.success(), "{help:?}");
    assert!(
        String::from_utf8_lossy(&help.stdout).contains("setup"),
        "{help:?}"
    );
    let err = error(
        home.path(),
        &["providers", "claude-code-sdk/default", "setup"],
    );
    assert!(err.contains("claude-code-sdk/default"), "{err}");
    let err = error(home.path(), &["providers", "claude-code-sdk/work", "login"]);
    assert!(err.contains("claude auth login"), "{err}");
    // Nothing but the explicit setup installs the bridge, not even a first turn.
    let args = [
        "--plain",
        "--no-session",
        "--provider",
        "claude-code-sdk/work",
    ];
    let err = error(home.path(), &[&args[..], &["-p", "unused"]].concat());
    assert!(err.contains("claude-code-sdk"), "{err}");
    assert!(!home.path().join(".bruh/claude-code-sdk").exists());
}
