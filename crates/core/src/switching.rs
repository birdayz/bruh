//! Neutral core contracts for agent-initiated session switching (`sessions.switch`).
//!
//! Core never knows about terminals, browsers, sockets, or UI timers; frontends
//! supply a [`SessionSwitcher`] for preflight authority and execute the actual
//! three-phase switch once the issuing turn finishes normally. A frontend can
//! also queue navigation at an idle driver boundary without starting a turn.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::provider::ProviderId;

/// Bounded graceful teardown budget for outgoing background work on switch.
pub const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// Sub-second flicker guard: frontends only surface the teardown countdown once
/// graceful shutdown has lasted at least this long.
pub const COUNTDOWN_DELAY: Duration = Duration::from_millis(300);

/// Maximum Unicode scalar values allowed in a switch handoff message.
pub const MAX_HANDOFF_CHARS: usize = 65_536;

/// Host-authored prefix prepended to switch handoff messages delivered into a
/// destination session.
pub const HANDOFF_PREFIX: &str = "[session handoff from ";

/// Resolved destination session metadata validated at switch preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchTarget {
    pub id: String,
    pub path: PathBuf,
    pub name: Option<String>,
    pub provider: ProviderId,
    pub model: String,
    pub project: String,
}

impl SwitchTarget {
    /// Human-readable target label without exposing full host paths.
    pub fn label(&self) -> String {
        if let Some(name) = &self.name
            && !name.trim().is_empty()
        {
            return name.clone();
        }
        self.path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .filter(|stem| !stem.is_empty())
            .unwrap_or_else(|| self.id.clone())
    }
}

/// Snapshot of active outgoing session work that will be gracefully stopped on switch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwitchStops {
    pub processes: usize,
    pub active_agents: usize,
}

/// An accepted turn-end session switch request queued on an agent's inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchRequest {
    pub switch_id: String,
    pub generation: u64,
    /// Coordinator call ID that queued this request; if that execution fails
    /// before returning, core withdraws the pending switch automatically.
    pub call_id: Option<String>,
    pub target: SwitchTarget,
    /// Validated raw handoff text; wrapped with provenance when delivered to target.
    pub handoff: Option<String>,
    pub stops: SwitchStops,
}

/// Compact summary returned by `self.inspect`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSwitchSummary {
    pub switch_id: String,
    pub target_id: String,
}

/// Lifecycle phase of an in-flight session switch, reported to frontends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchPhase {
    Preparing,
    Closing,
    Switched,
    Failed,
}

/// Neutral progress payload carried in core events and frontend projections.
/// Durations are always relative so clients anchor countdowns on their own
/// monotonic clocks without wall-clock skew.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchProgress {
    pub phase: SwitchPhase,
    pub target_id: String,
    pub target_label: String,
    pub remaining_ms: u64,
    pub total_ms: u64,
    pub processes: usize,
    pub active_agents: usize,
    pub error: Option<String>,
}

/// Stable opaque catalog handle for a session journal path (FNV-1a 48-bit).
/// Canonicalizes existing paths so symlinked session directories hash
/// identically across stores and writers; nonexistent test paths hash as given.
pub fn session_handle(path: &Path) -> String {
    let canonical = canonical_or_normalized(path);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in canonical.as_os_str().as_encoded_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("s{:012x}", h & 0xffff_ffff_ffff)
}

/// Best-effort canonical path for identity checks and handle hashing.
pub fn canonical_or_normalized(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Compare two session journal paths by canonical file identity (symlink-safe).
pub fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    canonical_or_normalized(a) == canonical_or_normalized(b)
}

/// Validate a handoff message before queuing a switch.
pub fn validate_handoff(text: &str) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("invalid_handoff: handoff message cannot be empty".into());
    }
    if text.chars().count() > MAX_HANDOFF_CHARS {
        return Err(format!(
            "invalid_handoff: handoff exceeds {MAX_HANDOFF_CHARS} characters"
        ));
    }
    Ok(text.to_owned())
}

/// Wrap raw handoff text with an unforgeable host provenance header.
pub fn format_handoff(source_label: &str, source_id: Option<&str>, handoff: &str) -> String {
    let clean_label = source_label
        .replace(['\r', '\n', ']'], " ")
        .trim()
        .to_owned();
    let label = if clean_label.is_empty() {
        "previous session"
    } else {
        clean_label.as_str()
    };
    match source_id {
        Some(id) if !id.is_empty() => {
            format!("{HANDOFF_PREFIX}{label} ({id})]\n{handoff}")
        }
        _ => format!("{HANDOFF_PREFIX}{label}]\n{handoff}"),
    }
}

/// Frontend-supplied preflight authority for `sessions.switch`.
///
/// Separate from `SessionStore` read access and `SessionMessenger`: only
/// interactive root sessions supply one.
#[async_trait]
pub trait SessionSwitcher: Send + Sync {
    /// Validate switching from `source_path` into `target_path` using this
    /// frontend's authoritative rules (sidecar settings, daemon directory,
    /// privilege profile, existing cwd, live/closing checks, active work).
    async fn preflight(
        &self,
        source_path: Option<&Path>,
        target_path: &Path,
        target_id: &str,
        has_handoff: bool,
    ) -> Result<(SwitchTarget, SwitchStops), String>;

    /// Propagate this grant across request-pinned `HarnessHost` snapshots.
    fn snapshot(&self) -> Option<Arc<dyn SessionSwitcher>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_validation_and_formatting() {
        assert!(validate_handoff("").is_err());
        assert!(validate_handoff("   \n\t  ").is_err());
        assert!(validate_handoff(&"a".repeat(MAX_HANDOFF_CHARS + 1)).is_err());
        assert_eq!(
            validate_handoff("check middleware").unwrap(),
            "check middleware"
        );
        assert_eq!(
            format_handoff("Auth refactor", Some("s0123456789ab"), "Check refresh."),
            "[session handoff from Auth refactor (s0123456789ab)]\nCheck refresh."
        );
    }

    #[test]
    fn same_file_and_handle_resolve_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.jsonl");
        std::fs::write(&real, "").unwrap();
        #[cfg(unix)]
        {
            let link = dir.path().join("link.jsonl");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(same_file(&real, &link));
            assert_eq!(session_handle(&real), session_handle(&link));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn observed_teardown_reports_counts_and_kill_now_escalates_immediately() {
        use crate::process::{Group, Scope, isolate, terminate_scopes_observed};
        use std::sync::{Arc, Mutex};

        let scope = Scope::new();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "trap '' TERM; sleep 30"]);
        isolate(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let _group = Group::adopt_in(child.id(), &scope);
        // Give sh a moment to install its TERM trap.
        tokio::time::sleep(Duration::from_millis(80)).await;

        let (kill_tx, kill_rx) = tokio::sync::watch::channel(false);
        let counts: Arc<Mutex<Vec<usize>>> = Arc::default();
        let seen = counts.clone();
        let started = tokio::time::Instant::now();
        let killer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = kill_tx.send(true);
        });
        terminate_scopes_observed(
            std::slice::from_ref(&scope),
            Duration::from_secs(10),
            kill_rx,
            |remaining, _| seen.lock().unwrap().push(remaining),
        )
        .await;
        killer.await.unwrap();
        let _ = child.wait().await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "kill_now waited {elapsed:?}"
        );
        let seen = counts.lock().unwrap();
        assert_eq!(seen.first().copied(), Some(1));
        assert_eq!(seen.last().copied(), Some(0));
        assert!(scope.is_closed());
    }

    #[tokio::test]
    async fn driver_seals_on_clean_switch_and_cancels_on_stop_or_human_input() {
        use crate::driver::{News, start_owned};
        use crate::mock::Mock;
        use crate::plugin::PluginInput;
        use crate::{Agent, Registry, ToolCtx};

        let target = SwitchTarget {
            id: "s000000000001".into(),
            path: PathBuf::from("/sessions/target.jsonl"),
            name: Some("Target".into()),
            provider: ProviderId::default_instance("mock"),
            model: "mock-1".into(),
            project: "/project".into(),
        };

        // 1. Clean turn with pending switch emits Ended -> Switch and seals inbox.
        let provider = Arc::new(Mock::new(
            serde_json::from_str(r#"{"steps":[{"text":"Switching now."}]}"#).unwrap(),
        ));
        let agent = Agent::new(
            provider,
            Registry::new(),
            ToolCtx {
                cwd: PathBuf::from("/project"),
            },
        );
        let inbox = agent.inbox();
        let (mut root, run) = start_owned(agent);
        let driver = tokio::spawn(run);
        inbox
            .queue_switch_for(
                inbox.generation(),
                None,
                target.clone(),
                Some("continue".into()),
                SwitchStops::default(),
            )
            .unwrap();
        inbox.push_user("go");
        // Wait: human input accepted in the turn cancels the pre-queued switch!
        let mut saw_cancel_notice = false;
        let mut saw_switch = false;
        while let Some(news) = tokio::time::timeout(Duration::from_secs(2), root.news.recv())
            .await
            .unwrap()
        {
            match news {
                News::Event(crate::Event::Notice { source, message })
                    if source == "session" && message.contains("cancelled switch") =>
                {
                    saw_cancel_notice = true;
                }
                News::Switch(_) => saw_switch = true,
                News::Ended(_) => break,
                _ => {}
            }
        }
        assert!(
            saw_cancel_notice,
            "new human input should cancel pending switch"
        );
        assert!(!saw_switch);
        assert!(!inbox.is_sealed_for_switch());

        // 2. Handoff turn enforces 1-hop limit; human input resets it.
        let provider2 = Arc::new(Mock::new(
            serde_json::from_str(r#"{"steps":[{"text":"handled"},{"text":"after human"}]}"#)
                .unwrap(),
        ));
        let mut agent2 = Agent::new(
            provider2,
            Registry::new(),
            ToolCtx {
                cwd: PathBuf::from("/project"),
            },
        );
        let inbox2 = agent2.inbox();
        inbox2.push_plugin(PluginInput::handoff("[session handoff from A]\nwork"));
        let (tx, _rx) = crate::event::channel();
        assert!(agent2.run_pending(&tx).await.unwrap());
        assert!(inbox2.is_handoff_turn());
        let err = inbox2
            .queue_switch_for(
                inbox2.generation(),
                None,
                target.clone(),
                Some("hop 2".into()),
                SwitchStops::default(),
            )
            .unwrap_err();
        assert!(err.contains("handoff_limit:"), "{err}");
        // Switching WITHOUT handoff is allowed, and human input resets handoff turn.
        inbox2.push_user("now human speaks");
        assert!(agent2.run_pending(&tx).await.unwrap());
        assert!(!inbox2.is_handoff_turn());
        inbox2
            .queue_switch_for(
                inbox2.generation(),
                None,
                target,
                Some("allowed now".into()),
                SwitchStops::default(),
            )
            .unwrap();

        drop(root);
        let _ = driver.await;
    }
}
