//! Provider selectors use the complete type/name identity at the CLI boundary.
use std::process::{Command, Stdio};

#[test]
fn provider_flags_reject_unqualified_implementation_names_before_startup() {
    let home = tempfile::tempdir().unwrap();
    for flag in ["--provider", "-p"] {
        let output = Command::new(env!("CARGO_BIN_EXE_bruh"))
            .args([flag, "mock", "--plain", "--no-session"])
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "{flag} accepted an unqualified type"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("type/name"), "{flag}: {stderr}");
        assert!(!home.path().join(".bruh").exists());
    }
}
