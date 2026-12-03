//! Redistribution notices remain available in a standalone, offline executable.
use std::process::{Command, Stdio};

fn command(home: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .current_dir(home)
        .stdin(Stdio::null());
    command
}

#[test]
fn licenses_prints_the_complete_embedded_notices_without_loading_configuration() {
    let home = tempfile::tempdir().unwrap();
    let config_dir = home.path().join(".bruh");
    std::fs::create_dir(&config_dir).unwrap();
    let config = config_dir.join("config.yaml");
    std::fs::write(&config, "invalid: [configuration").unwrap();

    let output = command(home.path()).arg("licenses").output().unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "{}\n{}",
            include_str!("../../../LICENSE"),
            include_str!("../../../THIRD_PARTY_NOTICES.md"),
        )
    );
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        "invalid: [configuration"
    );
    assert_eq!(std::fs::read_dir(&config_dir).unwrap().count(), 1);
}

#[test]
fn licenses_rejects_extra_arguments_without_starting_an_agent() {
    let home = tempfile::tempdir().unwrap();
    let output = command(home.path())
        .args(["licenses", "unexpected"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage: bruh licenses"));
    assert!(!home.path().join(".bruh").exists());
}
