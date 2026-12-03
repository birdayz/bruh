//! Opportunistic metadata maintenance for frontends without a core driver.
//!
//! Plain mode has no live title/status surface: these events stay out of piped
//! assistant output. Core still journals auxiliary diagnostics and token usage.
use anyhow::Result;
use bruh_core::{Agent, event};

pub(crate) fn enabled() -> bool {
    !bruh_core::mock::active() || bruh_core::mock::automatic_names_enabled()
}

pub(crate) async fn maintain(agent: &mut Agent) -> Result<()> {
    let (tx, rx) = event::channel();
    drop(rx);
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        agent.auto_name_if_due(&tx),
    )
    .await;
    agent.settle_automatic_names(&tx)?;
    match outcome {
        Ok(result) => result,
        // Dropping the request cancels it; the attempt cursor prevents a busy
        // retry on identical conversation, and settlement retains accounting.
        Err(_) => Ok(()),
    }
}

/// Also called by the outer owner after it drops a preempted maintenance future.
pub(crate) fn settle(agent: &mut Agent) -> Result<()> {
    let (tx, rx) = event::channel();
    drop(rx);
    agent.settle_automatic_names(&tx)
}
