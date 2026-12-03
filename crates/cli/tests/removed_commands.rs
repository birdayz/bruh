//! Removed frontends fail at once instead of becoming a model prompt.
use std::process::{Command, Stdio};

#[test]
fn acp_stdio_is_refused_without_starting_an_agent() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args(["acp", "stdio"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ACP support was removed"));
    assert!(!home.path().join(".bruh").exists());
}
