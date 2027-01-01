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
                "Set a key and choose its provider:",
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
