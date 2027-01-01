//! Opt-in passive plan-usage read through the installed Claude Code login.
//! No prompt or inference: `claude auth status` plus one SDK control request.
//! Prints categories and meter facts only, never account identity.
use anyhow::{Result, ensure};
use bruh_claude_code_sdk::ClaudeCodeSdk;
use bruh_core::provider::Provider;
use bruh_core::provider::quota::QuotaRefresh;
use std::time::Instant;

#[tokio::main]
async fn main() -> Result<()> {
    ensure!(
        std::env::args().nth(1).as_deref() == Some("--live"),
        "Explicit opt-in required: cargo run -p bruh-claude-code-sdk --example live_quota_probe -- --live"
    );
    if std::env::args().any(|arg| arg == "--setup") {
        bruh_claude_code_sdk::setup().await?;
    }
    let provider = ClaudeCodeSdk::new();
    provider.ready()?;
    for refresh in [QuotaRefresh::Refresh, QuotaRefresh::IfStale] {
        let started = Instant::now();
        let report = provider.quota(refresh).await;
        report.validate()?;
        println!(
            "{refresh:?}: {:?} in {} ms, fresh for {:?}",
            report.status,
            started.elapsed().as_millis(),
            report.fresh_for
        );
        for meter in report.snapshot.iter().flat_map(|snapshot| &snapshot.meters) {
            println!(
                "  {:?} group={:?} scope={:?} {:?} primary={:?} severity={:?} resets={}",
                meter.source_window_label,
                meter.source_group_label,
                meter.source_scope_labels,
                meter.measure,
                meter.source_primary,
                meter.source_severity,
                meter.resets_at.is_some()
            );
        }
    }
    Ok(())
}
