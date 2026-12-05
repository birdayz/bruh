mod harness;

use std::time::{Duration, Instant};

use harness::{Session, key, says};

#[test]
fn help_advertises_legacy_sse_support() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == "MCP HTTP transport: legacy SSE supported")
    );
}

#[test]
fn a_hung_mcp_initialization_does_not_delay_the_ui() {
    let started = Instant::now();
    let mut pty = Session::new(&says("noted"))
        .size(80, 12)
        .kitty()
        .config(
            "version: 1\nmcp:\n  slow:\n    stdio:\n      command: /bin/sh\n      args: [\"-c\", \"sleep 1000\"]\n",
        )
        .start();

    // The server never answers, so a startup that waited for it would never
    // finish; the bound only has to be short of "never", not short of a loaded
    // machine's slowest startup.
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "MCP initialization blocked TUI startup"
    );
    assert!(pty.vt.prompt().is_some());
    pty.send(key::CTRL_M);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("slow") && row.contains("CONNECTING"))
    });
}
