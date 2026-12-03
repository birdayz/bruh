use std::time::Duration;

use super::*;

#[cfg(unix)]
#[test]
fn open_browser_does_not_wait_for_foreground_opener_to_exit() {
    let started = std::time::Instant::now();
    let mut command = std::process::Command::new("sleep");
    command.arg("5");
    open_browser_command(command).unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn open_browser_reports_missing_opener() {
    let command = std::process::Command::new("bruh-nonexistent-browser-opener-binary");
    assert!(open_browser_command(command).is_err());
}
