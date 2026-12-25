//! Two observations, checked against the code.

use std::time::Duration;

use bruh_config::runtime::{Runtime, Values};
use bruh_config::{Config, ConfigHub, ConfigOrigin, MemoryLoader};

/// `Runtime::close` (crates/config/src/runtime.rs:462-467) joins every section
/// task, and a managed section's task waits for the drain of every generation
/// it retired, the one it closes included (runtime.rs:245-248, 505-508). So it
/// returns only when every lease has been dropped, also for `Values`
/// components, whose cleanup hook does nothing (runtime.rs:52-54).
#[tokio::test]
async fn runtime_close_waits_for_every_lease() {
    let config = Config {
        version: 1,
        ..Config::default()
    };
    let loader = MemoryLoader::new(config.clone());
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let handle = hub.handle();
    let mut runtime = Runtime::new(config, ["retry"]);
    let retry = runtime
        .register("retry", |c: &Config| c.retry, Values(|policy| Ok(policy)))
        .await
        .unwrap();
    runtime.attach(handle.clone()).unwrap();
    runtime.settle(&handle).await.unwrap();

    // An operation that is still running at shutdown.
    let lease = retry.pin().unwrap();
    let close = tokio::spawn(runtime.close());
    tokio::time::sleep(Duration::from_millis(700)).await;
    eprintln!("with a lease outstanding, close() finished: {}", close.is_finished());
    assert!(!close.is_finished(), "close() waits for the lease");
    drop(lease);
    tokio::time::timeout(Duration::from_secs(5), close)
        .await
        .expect("close() returns once the lease is dropped")
        .unwrap();
    hub.close().await;
}

/// The writers differ in what they check (crates/config/src/schema.rs):
/// `update_mcp_server` validates the whole configuration as the hub would
/// (1494, 1553-1561); `save_mcp_enabled` (1446-1467) and `save_selection`
/// (1426-1444) only parse it. With a file the hub already rejects for an
/// unrelated reason, the toggle is written and reported as done, and has no
/// live effect; the full edit is refused.
#[test]
fn the_toggle_writer_writes_a_file_the_hub_rejects() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        "version: 1\nagents:\n  max_live: 0\nmcp:\n  servers:\n    docs:\n      stdio:\n        command: docs-server\n",
    )
    .unwrap();
    let origin = ConfigOrigin::rooted(dir.path());
    let before = bruh_config::load(&path).unwrap();
    assert!(bruh_config::validate(before, &origin).is_err(), "the hub rejects this file");

    let toggled = bruh_config::save_mcp_enabled(&path, "docs", false);
    eprintln!("save_mcp_enabled: {toggled:?}");
    assert!(toggled.is_ok());
    let after = bruh_config::load(&path).unwrap();
    assert!(!after.mcp.servers["docs"].enabled, "the toggle is in the file");
    assert!(bruh_config::validate(after, &origin).is_err(), "and the hub still rejects it");

    let edited = bruh_config::update_mcp_server(&path, "docs", |server| Ok(server.cloned()));
    eprintln!("update_mcp_server: {:?}", edited.as_ref().map_err(|e| e.to_string()));
    assert!(edited.is_err(), "the full edit refuses to write it");
}
