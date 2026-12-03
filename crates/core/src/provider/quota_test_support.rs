//! Feature-gated, data-only quota fixtures and controlled consumer fakes.
//!
//! These reports do not simulate cache policy: real cache tests must drive the
//! real helper's source/auth/clock seams. No external I/O, rendering, auth data,
//! or inferred model membership lives here.

use super::quota::*;
use super::{Provider, Request, Response};
use crate::event::EventTx;
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::{Notify, oneshot};

pub fn assert_report_contract(report: &QuotaReport) {
    assert_eq!(report.validate(), Ok(()), "invalid quota report");
}

/// Deterministic source-shaped facts, including hostile inert metadata and exact
/// integers. They contain no frontend expectations or actual account readings.
pub fn example_snapshot() -> QuotaSnapshot {
    let observed_at = SystemTime::UNIX_EPOCH + Duration::new(1_800_000_000, 123_456_789);
    let mut parent = QuotaMeter::unknown();
    parent.id = Some("allowance-status".into());
    parent.allowed = Some(false);
    parent.limit_reached = Some(true);
    let mut short = QuotaMeter::unknown();
    short.id = Some("allowance-short".into());
    short.source_label = Some("<script>alert(1)</script>\u{1b}[31m&".into());
    short.source_group_label = Some("Shared group".into());
    short.source_scope_labels = vec!["Provider model group".into(), "Surface label".into()];
    short.source_window_label = Some("arbitrary short window".into());
    short.duration = Some(Duration::from_secs(18_001));
    short.resets_at = Some(observed_at + Duration::from_secs(123));
    short.measure = QuotaMeasure::UsedFraction(1.0);
    short.source_primary = Some(true);
    short.source_severity = Some(QuotaSourceSeverity::Warning);
    let mut long = short.clone();
    long.id = Some("allowance-long".into());
    long.source_window_label = Some("long window".into());
    long.duration = Some(Duration::from_secs(604_801));
    long.resets_at = None;
    long.measure = QuotaMeasure::UsedFraction(0.05);
    long.source_primary = Some(false);
    long.source_severity = Some(QuotaSourceSeverity::Other("unrecognized severity".into()));
    let mut amount = QuotaMeter::unknown();
    amount.measure = QuotaMeasure::RemainingAmount {
        value: 9_007_199_254_740_993,
        unit: None,
    };
    amount.applicability = QuotaApplicability::Models(vec!["model-a".into(), "alias-a".into()]);
    let mut unlimited = QuotaMeter::unknown();
    unlimited.measure = QuotaMeasure::Unlimited;
    unlimited.applicability = QuotaApplicability::AllModels;
    let mut disabled = QuotaMeter::unknown();
    disabled.disabled = Some(true);
    QuotaSnapshot {
        observed_at,
        meters: vec![parent, short, long, amount, unlimited, disabled],
    }
}

/// Literal reports covering each neutral status, empty/unknown/amount/unlimited,
/// successful stale data, and both kinds of failed observation.
pub fn report_scenarios() -> Vec<QuotaReport> {
    let snapshot = example_snapshot();
    let mut reports = vec![
        QuotaReport::unsupported(),
        QuotaReport::ready(
            QuotaSnapshot {
                observed_at: snapshot.observed_at,
                meters: vec![],
            },
            Duration::ZERO,
            Duration::from_secs(60),
        ),
        QuotaReport::ready(
            snapshot.clone(),
            Duration::from_secs(7),
            Duration::from_secs(53),
        ),
        QuotaReport::ready(snapshot.clone(), Duration::from_secs(61), Duration::ZERO),
        QuotaReport::failed(QuotaError::new(QuotaErrorKind::Transport), None),
        QuotaReport::failed(
            QuotaError::new(QuotaErrorKind::Timeout),
            Some((snapshot, Duration::from_secs(90))),
        ),
    ];
    for kind in [
        QuotaErrorKind::AuthenticationRequired,
        QuotaErrorKind::PermissionDenied,
        QuotaErrorKind::NoData,
        QuotaErrorKind::RateLimited,
        QuotaErrorKind::Timeout,
        QuotaErrorKind::Transport,
        QuotaErrorKind::InvalidResponse,
    ] {
        reports.push(QuotaReport::unavailable(QuotaError::new(kind)));
    }
    reports
}

enum Reply {
    Immediate(QuotaReport),
    Held(oneshot::Receiver<QuotaReport>),
}

#[derive(Default)]
struct Counters {
    calls: AtomicUsize,
    active: AtomicUsize,
    cancelled: AtomicUsize,
    changed: Notify,
}

/// Queue complete reports without inventing cache/normalization behavior.
/// An empty queue is unsupported; catalog enumeration never consumes the queue.
#[derive(Default)]
pub struct ScriptedQuotaProvider {
    replies: Mutex<VecDeque<Reply>>,
    counters: Arc<Counters>,
}

impl ScriptedQuotaProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, report: QuotaReport) {
        assert_report_contract(&report);
        self.replies
            .lock()
            .unwrap()
            .push_back(Reply::Immediate(report));
    }

    /// Caller owns completion; dropping this handle ends the read with NoData.
    pub fn push_held(&self) -> QuotaCompletion {
        let (sender, receiver) = oneshot::channel();
        self.replies
            .lock()
            .unwrap()
            .push_back(Reply::Held(receiver));
        QuotaCompletion(sender)
    }

    pub fn call_count(&self) -> usize {
        self.counters.calls.load(Ordering::SeqCst)
    }
    pub fn active_count(&self) -> usize {
        self.counters.active.load(Ordering::SeqCst)
    }
    /// Held reads dropped before completion (not completed reads).
    pub fn drop_count(&self) -> usize {
        self.counters.cancelled.load(Ordering::SeqCst)
    }

    /// Deterministic start barrier, avoiding sleeps or scheduling assumptions.
    pub async fn wait_for_calls(&self, count: usize) {
        loop {
            let notified = self.counters.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.call_count() >= count {
                return;
            }
            notified.await;
        }
    }
}

pub struct QuotaCompletion(oneshot::Sender<QuotaReport>);
impl QuotaCompletion {
    /// Returns false if the consumer already cancelled.
    pub fn complete(self, report: QuotaReport) -> bool {
        assert_report_contract(&report);
        self.0.send(report).is_ok()
    }
}

struct ReadGuard {
    counters: Arc<Counters>,
    completed: bool,
}
impl Drop for ReadGuard {
    fn drop(&mut self) {
        self.counters.active.fetch_sub(1, Ordering::SeqCst);
        if !self.completed {
            self.counters.cancelled.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl Provider for ScriptedQuotaProvider {
    fn name(&self) -> &str {
        "scripted-quota"
    }
    fn default_model(&self) -> &str {
        "model-a"
    }

    async fn quota(&self, _refresh: QuotaRefresh) -> QuotaReport {
        self.counters.calls.fetch_add(1, Ordering::SeqCst);
        self.counters.active.fetch_add(1, Ordering::SeqCst);
        self.counters.changed.notify_waiters();
        let mut guard = ReadGuard {
            counters: self.counters.clone(),
            completed: false,
        };
        let reply = self.replies.lock().unwrap().pop_front();
        let report = match reply {
            Some(Reply::Immediate(report)) => report,
            Some(Reply::Held(receiver)) => receiver.await.unwrap_or_else(|_| {
                QuotaReport::failed(QuotaError::new(QuotaErrorKind::NoData), None)
            }),
            None => QuotaReport::unsupported(),
        };
        guard.completed = true;
        report
    }

    async fn stream(&self, _req: Request<'_>, _tx: &EventTx) -> anyhow::Result<Response> {
        anyhow::bail!("scripted quota provider does not perform inference")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_scenarios_satisfy_contract_and_preserve_independent_facts() {
        for report in report_scenarios() {
            assert_report_contract(&report);
        }
        let snapshot = example_snapshot();
        assert_eq!(snapshot.meters.len(), 6);
        assert_eq!(
            snapshot
                .observed_at
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos(),
            123_456_789
        );
        assert_eq!(snapshot.meters[0].measure, QuotaMeasure::Unknown);
        assert_eq!(snapshot.meters[0].allowed, Some(false));
        assert_eq!(snapshot.meters[0].limit_reached, Some(true));
        assert_eq!(snapshot.meters[1].measure, QuotaMeasure::UsedFraction(1.0));
        assert_eq!(snapshot.meters[2].measure, QuotaMeasure::UsedFraction(0.05));
        for window in &snapshot.meters[1..3] {
            assert_eq!(window.allowed, None);
            assert_eq!(window.limit_reached, None);
        }
        assert_eq!(
            snapshot.meters[1].source_scope_labels,
            ["Provider model group", "Surface label"]
        );
        assert_eq!(
            snapshot.meters[3].measure,
            QuotaMeasure::RemainingAmount {
                value: 9_007_199_254_740_993,
                unit: None
            }
        );
        assert_eq!(
            snapshot.meters[3].applicability,
            QuotaApplicability::Models(vec!["model-a".into(), "alias-a".into()])
        );
    }

    #[test]
    fn invalid_report_combinations_are_rejected() {
        let snapshot = example_snapshot();
        let mut report = QuotaReport::unsupported();
        report.status = QuotaStatus::Ready;
        assert_eq!(report.validate(), Err(QuotaValidationError::StatusSnapshot));
        for status in [
            QuotaStatus::Unsupported,
            QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::NoData)),
        ] {
            let mut report = QuotaReport::ready(snapshot.clone(), Duration::ZERO, Duration::ZERO);
            report.status = status;
            assert_eq!(report.validate(), Err(QuotaValidationError::StatusSnapshot));
        }
        let mut report = QuotaReport::ready(snapshot.clone(), Duration::ZERO, Duration::ZERO);
        report.age = None;
        assert_eq!(report.validate(), Err(QuotaValidationError::SnapshotTiming));
        let mut report = QuotaReport::unsupported();
        report.fresh_for = Some(Duration::ZERO);
        assert_eq!(report.validate(), Err(QuotaValidationError::SnapshotTiming));
        let mut report = QuotaReport::failed(
            QuotaError::new(QuotaErrorKind::Transport),
            Some((snapshot.clone(), Duration::ZERO)),
        );
        report.fresh_for = Some(Duration::from_secs(1));
        assert_eq!(
            report.validate(),
            Err(QuotaValidationError::FailedFreshness)
        );
        for kind in [
            QuotaErrorKind::AuthenticationRequired,
            QuotaErrorKind::PermissionDenied,
        ] {
            let report = QuotaReport::failed(
                QuotaError::new(kind),
                Some((snapshot.clone(), Duration::ZERO)),
            );
            assert_eq!(
                report.validate(),
                Err(QuotaValidationError::AuthenticationSnapshot)
            );
        }
    }

    #[test]
    fn validation_bounds_not_permission_or_rendering_policy() {
        for fraction in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.1] {
            let mut meter = QuotaMeter::unknown();
            meter.measure = QuotaMeasure::UsedFraction(fraction);
            assert_eq!(meter.validate(), Err(QuotaValidationError::InvalidFraction));
        }
        let mut meter = QuotaMeter::unknown();
        meter.measure = QuotaMeasure::UsedFraction(1.5);
        meter.allowed = Some(true);
        meter.limit_reached = Some(true);
        assert_eq!(meter.validate(), Ok(()));
        for value in [i64::MIN, i64::MAX] {
            meter.measure = QuotaMeasure::RemainingAmount { value, unit: None };
            assert_eq!(meter.validate(), Ok(()));
        }
        meter.source_scope_labels = vec!["duplicate".into(); MAX_SCOPE_LABELS];
        assert_eq!(meter.validate(), Ok(()));
        meter.source_scope_labels.push("duplicate".into());
        assert_eq!(
            meter.validate(),
            Err(QuotaValidationError::TooManyScopeLabels)
        );
        meter.source_scope_labels.clear();
        meter.source_label = Some("x".repeat(MAX_TEXT_BYTES + 1));
        assert_eq!(meter.validate(), Err(QuotaValidationError::TextTooLong));
        meter.source_label = None;
        meter.applicability = QuotaApplicability::Models(vec![]);
        assert_eq!(meter.validate(), Err(QuotaValidationError::ModelIds));
        meter.applicability = QuotaApplicability::Models(vec!["m".into(); MAX_MODEL_IDS + 1]);
        assert_eq!(meter.validate(), Err(QuotaValidationError::ModelIds));
        let snapshot = QuotaSnapshot {
            observed_at: SystemTime::UNIX_EPOCH,
            meters: vec![QuotaMeter::unknown(); MAX_METERS + 1],
        };
        assert_eq!(
            snapshot.validate(),
            Err(QuotaValidationError::TooManyMeters)
        );
    }

    #[tokio::test]
    async fn consumer_enumeration_does_not_read_and_reports_replace_literally() {
        let provider = ScriptedQuotaProvider::new();
        for report in report_scenarios() {
            provider.push(report);
        }
        assert_eq!(provider.models().await, ["model-a"]);
        assert_eq!(provider.call_count(), 0);
        for expected in report_scenarios() {
            let report = provider.quota(QuotaRefresh::IfStale).await;
            assert_eq!(report, expected);
            assert_report_contract(&report);
        }
        assert_eq!(provider.active_count(), 0);
        assert_eq!(provider.drop_count(), 0);
        assert_eq!(
            provider.quota(QuotaRefresh::Refresh).await,
            QuotaReport::unsupported()
        );
    }

    #[tokio::test]
    async fn controlled_completion_and_cancellation_are_deterministic() {
        let provider = Arc::new(ScriptedQuotaProvider::new());
        let completion = provider.push_held();
        let reader = provider.clone();
        let task = tokio::spawn(async move { reader.quota(QuotaRefresh::Refresh).await });
        provider.wait_for_calls(1).await;
        assert_eq!(provider.active_count(), 1);
        let expected = report_scenarios().remove(2);
        assert!(completion.complete(expected.clone()));
        assert_eq!(task.await.unwrap(), expected);
        assert_eq!(provider.active_count(), 0);
        assert_eq!(provider.drop_count(), 0);
        let completion = provider.push_held();
        let reader = provider.clone();
        let task = tokio::spawn(async move { reader.quota(QuotaRefresh::IfStale).await });
        provider.wait_for_calls(2).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(provider.active_count(), 0);
        assert_eq!(provider.drop_count(), 1);
        assert!(!completion.complete(QuotaReport::unsupported()));
    }

    #[tokio::test]
    async fn default_hook_is_unsupported_without_stream_io() {
        struct Bare;
        #[async_trait]
        impl Provider for Bare {
            fn name(&self) -> &str {
                "bare"
            }
            fn default_model(&self) -> &str {
                "model"
            }
            async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
                panic!("quota must not perform inference")
            }
        }
        assert_eq!(
            Bare.quota(QuotaRefresh::IfStale).await,
            QuotaReport::unsupported()
        );
        assert_eq!(
            Bare.quota(QuotaRefresh::Refresh).await,
            QuotaReport::unsupported()
        );
    }
}
