//! Subscription-quota presentation and owned on-demand reads. Nothing here
//! changes catalogs, login, selection, or inference state.

use std::sync::Arc;

use bruh_core::provider::ProviderId;
use bruh_core::provider::quota::{MAX_METERS, MAX_MODEL_IDS, MAX_SCOPE_LABELS, MAX_TEXT_BYTES};
use bruh_proto::pb;
use crossterm::event::KeyCode;
use futures_util::future::BoxFuture;
use pb::__buffa::oneof::{quota_applicability, quota_measure, quota_source_severity};
use ratatui::{
    Frame,
    style::{Color, Style},
    text::Line,
    widgets::Paragraph,
};
use std::{collections::HashMap, time::Duration};

use crate::link::{Providers, provider_id};
use tokio::time::Instant;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

struct Focus {
    provider: ProviderId,
}

struct Observation {
    report: pb::QuotaReport,
    received: Instant,
}

pub(crate) struct Completion {
    epoch: u64,
    provider: ProviderId,
    report: pb::QuotaReport,
}

#[derive(Default)]
pub(crate) struct Pane {
    focus: Option<Focus>,
    reports: HashMap<ProviderId, Observation>,
    pending: Option<BoxFuture<'static, Completion>>,
    epoch: u64,
    scroll: usize,
}

pub(crate) enum Outcome {
    Stay,
    ClosePicker,
}

impl Pane {
    pub(crate) fn is_open(&self) -> bool {
        self.focus.is_some()
    }
    pub(crate) fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn open(&mut self, providers: &Arc<dyn Providers>, provider: ProviderId) {
        self.close();
        self.focus = Some(Focus { provider });
        self.start(providers, false);
    }

    /// `refresh` bypasses the provider's freshness, not its cooldown.
    fn start(&mut self, providers: &Arc<dyn Providers>, refresh: bool) {
        // Repeated refresh while loading is not a second request or waiter.
        if self.pending.is_some() {
            return;
        }
        let Some(focus) = &self.focus else {
            return;
        };
        if !providers
            .list()
            .providers
            .iter()
            .any(|p| p.id.as_option().map(provider_id).as_ref() == Some(&focus.provider))
        {
            return;
        }
        let source = providers.clone();
        self.epoch = self.epoch.wrapping_add(1);
        let epoch = self.epoch;
        let provider = focus.provider.clone();
        // Only the provider can reverify account continuity. Do not display a
        // previous receipt while its identity check/source read is pending.
        self.reports.remove(&provider);
        self.pending = Some(Box::pin(async move {
            let report = match source.quota(&provider, refresh).await {
                Ok(response) => response
                    .report
                    .as_option()
                    .cloned()
                    .unwrap_or_else(unsupported),
                Err(_) => failed(pb::QuotaErrorKind::Transport),
            };
            Completion {
                epoch,
                provider,
                report,
            }
        }));
    }

    pub(crate) async fn next(&mut self) -> Completion {
        match self.pending.as_mut() {
            Some(future) => future.await,
            None => std::future::pending().await,
        }
    }

    pub(crate) fn accept(&mut self, completion: Completion) {
        if completion.epoch != self.epoch
            || self
                .focus
                .as_ref()
                .is_none_or(|focus| focus.provider != completion.provider)
        {
            return;
        }
        self.pending = None;
        // Bad optional metadata must not poison selection or produce misleading UI.
        let report = if valid(&completion.report) {
            completion.report
        } else {
            failed(pb::QuotaErrorKind::InvalidResponse)
        };
        self.reports.insert(
            completion.provider,
            Observation {
                report,
                received: Instant::now(),
            },
        );
        self.scroll = 0;
    }

    fn close(&mut self) {
        // Dropping the owned future drops the provider's quota waiter. No task is detached.
        self.pending = None;
        self.focus = None;
        self.reports.clear();
        self.epoch = self.epoch.wrapping_add(1);
        self.scroll = 0;
    }

    pub(crate) fn key(&mut self, code: KeyCode, providers: &Arc<dyn Providers>) -> Outcome {
        match code {
            KeyCode::Char('q') => {
                self.close();
                return Outcome::ClosePicker;
            }
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h' | 'u') => self.close(),
            KeyCode::Char('r') => self.start(providers, true),
            KeyCode::Up | KeyCode::Char('k') => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll = self.scroll.saturating_add(1),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(10),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Home => self.scroll = 0,
            _ => {}
        }
        Outcome::Stay
    }

    pub(crate) fn draw(&self, frame: &mut Frame) {
        let Some(focus) = &self.focus else {
            return;
        };
        let area = crate::panel::shell(
            frame,
            "Subscription quota",
            format!(
                "{} / {}",
                literal(&focus.provider.kind),
                literal(&focus.provider.name)
            ),
            crate::panel::hints(&[
                ("↑↓/jk", "scroll"),
                ("r", "refresh"),
                ("Esc/u", "back"),
                ("q", "close"),
            ]),
        );
        let lines = self.rows(area.width, Instant::now());
        let start = self
            .scroll
            .min(lines.len().saturating_sub(area.height as usize));
        let lines = lines
            .into_iter()
            .skip(start)
            .take(area.height as usize)
            .map(|(text, style)| Line::styled(text, style))
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(lines), area);
    }

    #[cfg(test)]
    fn lines(&self, width: u16, now: Instant) -> Vec<String> {
        self.rows(width, now)
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    }

    fn rows(&self, width: u16, now: Instant) -> Vec<(String, Style)> {
        let Some(focus) = &self.focus else {
            return vec![];
        };
        let mut out = Rows::default();
        out.push("Advisory subscription allowances · not billing or model availability".into());
        if self.is_loading() {
            out.push("Loading quota… · Esc cancels".into());
        }
        let Some(observation) = self.reports.get(&focus.provider) else {
            if !self.is_loading() {
                out.push("Quota not requested".into());
            }
            return wrap(out, width);
        };
        let report = &observation.report;
        let error = report.error.as_option();
        let status = report.status.as_known();
        match status {
            Some(pb::QuotaStatus::Unsupported) => out.push("Not supported by this provider".into()),
            Some(pb::QuotaStatus::Unavailable) => {
                out.push(format!("Quota unavailable: {}", error_label(error)))
            }
            Some(pb::QuotaStatus::Ready) => {}
            // A status this terminal does not know is a failure.
            _ => out.styled(
                format!("Refresh failed: {}", error_label(error)),
                Style::default().fg(Color::Red),
            ),
        }
        if !matches!(
            status,
            Some(pb::QuotaStatus::Ready | pb::QuotaStatus::Unsupported)
        ) && let Some(retry) = error
            .and_then(|error| error.retry_at.as_deref())
            .and_then(timestamp)
        {
            out.push(format!("Retry after: {retry}"));
        }
        let Some(snapshot) = report.snapshot.as_option() else {
            return wrap(out, width);
        };
        let elapsed = now.saturating_duration_since(observation.received);
        let age = report
            .age
            .as_option()
            .map(duration)
            .unwrap_or_default()
            .saturating_add(elapsed);
        let fresh = report
            .fresh_for
            .as_option()
            .map(duration)
            .unwrap_or_default()
            .saturating_sub(elapsed);
        out.styled(
            format!(
                "{} · age {}s{}",
                if fresh.is_zero() { "stale" } else { "observed" },
                age.as_secs(),
                if fresh.is_zero() {
                    String::new()
                } else {
                    format!(" · fresh for {}s", fresh.as_secs())
                }
            ),
            if fresh.is_zero() {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default()
            },
        );
        out.push(format!(
            "Observed at: {}",
            timestamp(&snapshot.observed_at)
                .unwrap_or_else(|| "timestamp outside display range".into())
        ));
        if snapshot.meters.is_empty() {
            out.push("No reported meters".into());
            return wrap(out, width);
        }
        for (index, meter) in snapshot.meters.iter().enumerate() {
            meter_lines(&mut out, meter, index);
        }
        wrap(out, width)
    }
}

#[derive(Default)]
struct Rows(Vec<(String, Style)>);

impl Rows {
    fn push(&mut self, text: String) {
        self.styled(text, Style::default());
    }
    fn styled(&mut self, text: String, style: Style) {
        self.0.push((text, style));
    }
}

fn meter_lines(out: &mut Rows, meter: &pb::QuotaMeter, index: usize) {
    let status_only = is_status_only(meter);
    out.push(String::new());
    let source_label = meter
        .source_label
        .as_deref()
        .filter(|label| !label.trim().is_empty());
    let source_window = meter
        .source_window_label
        .as_deref()
        .filter(|label| !label.trim().is_empty());
    let heading_source = source_label.or(source_window);
    out.push(
        source_label
            .map(literal)
            .or_else(|| source_window.map(window_label))
            .unwrap_or_else(|| {
                if status_only {
                    "Allowance status".into()
                } else {
                    meter.duration.as_option().map(duration).map_or_else(
                        || format!("Allowance {}", index + 1),
                        |duration| format!("{} window", duration_label(duration)),
                    )
                }
            }),
    );
    if let Some(group) = &meter.source_group_label
        && !group.trim().is_empty()
        && Some(group.as_str()) != heading_source
    {
        out.push(format!("  Group: {}", literal(group)));
    }
    for scope in &meter.source_scope_labels {
        if !scope.trim().is_empty() {
            out.push(format!("  Scope: {}", literal(scope)));
        }
    }
    if !status_only {
        out.push(match measure(meter) {
            Some(quota_measure::Kind::UsedFraction(value)) => {
                let remaining = (1.0 - value).max(0.0);
                let n = (remaining.min(1.0) * 12.0).round() as usize;
                let mut measure = format!("{}% remaining", percentage(remaining));
                if *value > 1.0 {
                    measure.push_str(&format!(" · {}% over limit", percentage(value - 1.0)));
                }
                if meter.disabled == Some(true) {
                    format!("  {measure}")
                } else {
                    format!("  [{}{}] {measure}", "█".repeat(n), "░".repeat(12 - n))
                }
            }
            Some(quota_measure::Kind::RemainingAmount(amount)) => match &amount.unit {
                Some(unit) => format!("  {} {} remaining", amount.value, literal(unit)),
                None => format!("  {} remaining (unit not supplied)", amount.value),
            },
            Some(quota_measure::Kind::Unlimited(_)) => "  explicitly unlimited".into(),
            Some(quota_measure::Kind::Unknown(_)) | None => "  usage unknown".into(),
        });
    }
    let mut flags = Vec::new();
    if let Some(allowed) = meter.allowed {
        flags.push(if allowed {
            "access allowed"
        } else {
            "access denied"
        });
    }
    if let Some(reached) = meter.limit_reached {
        flags.push(if reached {
            "limit reached"
        } else {
            "limit not reached"
        });
    }
    if meter.disabled == Some(true) {
        flags.push("Allowance inactive");
    }
    if !flags.is_empty() {
        out.push(format!("  {}", flags.join(" · ")));
    }
    if let Some(window) = source_window
        && Some(window) != heading_source
    {
        out.push(format!("  window: {}", literal(window)));
    }
    if let Some(length) = meter.duration.as_option().map(duration) {
        out.push(format!("  duration: {}", duration_label(length)));
    }
    if let Some(reset) = resets_at(meter) {
        out.push(format!("  resets at: {reset}"));
    }
    let text = match meter
        .source_severity
        .as_option()
        .and_then(|severity| severity.kind.as_ref())
    {
        Some(quota_source_severity::Kind::Known(known)) => match known.as_known() {
            Some(pb::quota_source_severity::Known::Warning) => Some("warning".into()),
            Some(pb::quota_source_severity::Known::Critical) => Some("critical".into()),
            _ => None,
        },
        Some(quota_source_severity::Kind::Other(text)) => {
            (!text.trim().is_empty()).then(|| literal(text))
        }
        None => None,
    };
    if let Some(text) = text {
        out.push(format!("  Status: {text}"));
    }
}

/// The meter's measure; `None` (absent, or a kind this terminal does not
/// know) reads as unknown.
fn measure(meter: &pb::QuotaMeter) -> Option<&quota_measure::Kind> {
    meter.measure.as_option()?.kind.as_ref()
}

/// When the meter resets, for display; `None` when absent or unreadable.
fn resets_at(meter: &pb::QuotaMeter) -> Option<String> {
    meter.resets_at.as_deref().and_then(timestamp)
}

/// A parent permission/status observation is not a missing quantitative window.
fn is_status_only(meter: &pb::QuotaMeter) -> bool {
    matches!(measure(meter), Some(quota_measure::Kind::Unknown(_)) | None)
        && (meter.allowed.is_some()
            || meter.limit_reached.is_some()
            || meter.disabled == Some(true))
        && meter
            .source_window_label
            .as_deref()
            .is_none_or(|window| window.trim().is_empty())
        && meter.duration.as_option().is_none()
        && resets_at(meter).is_none()
}

fn percentage(fraction: f64) -> String {
    let percent = format!("{:.1}", fraction * 100.0);
    percent.strip_suffix(".0").unwrap_or(&percent).to_string()
}

/// Improve readability of arbitrary source window text without assigning semantics.
fn window_label(label: &str) -> String {
    let words = label.replace('_', " ");
    let mut characters = words.chars();
    match characters.next() {
        Some(first) => literal(&format!("{}{}", first.to_uppercase(), characters.as_str())),
        None => String::new(),
    }
}

/// Exact elapsed units, not an assertion about calendar or rolling windows.
fn duration_label(duration: Duration) -> String {
    let mut seconds = duration.as_secs();
    let mut out = String::new();
    for (size, suffix) in [(86_400, "d"), (3_600, "h"), (60, "m")] {
        let value = seconds / size;
        seconds %= size;
        if value != 0 {
            out.push_str(&format!("{value}{suffix}"));
        }
    }
    if duration.subsec_nanos() != 0 {
        let fraction = format!("{:09}", duration.subsec_nanos());
        out.push_str(&format!("{seconds}.{}s", fraction.trim_end_matches('0')));
    } else if seconds != 0 || out.is_empty() {
        out.push_str(&format!("{seconds}s"));
    }
    out
}

fn error_label(error: Option<&pb::QuotaError>) -> &'static str {
    // Do not print arbitrary upstream diagnostics or banners as UI instructions.
    match error.and_then(|error| error.kind.as_known()) {
        Some(pb::QuotaErrorKind::AuthenticationRequired) => "authentication required (quota only)",
        Some(pb::QuotaErrorKind::PermissionDenied) => "permission denied (quota only)",
        Some(pb::QuotaErrorKind::NoData) => "No quota data available",
        Some(pb::QuotaErrorKind::RateLimited) => "rate limited",
        Some(pb::QuotaErrorKind::Timeout) => "timed out",
        Some(pb::QuotaErrorKind::Transport) => "source could not be reached",
        _ => "invalid source response",
    }
}

/// A protocol timestamp (RFC 3339) as UTC with its whole precision; `None`
/// when it is not one.
fn timestamp(value: &str) -> Option<String> {
    let time = chrono::DateTime::parse_from_rfc3339(value).ok()?;
    Some(
        time.with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
    )
}

/// A protocol duration; [`valid`] has checked its nanoseconds.
fn duration(value: &pb::QuotaDuration) -> Duration {
    Duration::new(value.seconds, value.nanos.min(999_999_999))
}

fn unsupported() -> pb::QuotaReport {
    pb::QuotaReport {
        status: pb::QuotaStatus::Unsupported.into(),
        ..Default::default()
    }
}

fn failed(kind: pb::QuotaErrorKind) -> pb::QuotaReport {
    pb::QuotaReport {
        status: pb::QuotaStatus::Failed.into(),
        error: pb::QuotaError {
            kind: kind.into(),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    }
}

/// The structural and size invariants every provider's report keeps
/// (`bruh_core::provider::quota`), checked again on what the host sent: a
/// report that breaks them is shown as an invalid response, not in part.
fn valid(report: &pb::QuotaReport) -> bool {
    let snapshot = report.snapshot.as_option();
    let present = snapshot.is_some();
    let age = report.age.as_option();
    let fresh_for = report.fresh_for.as_option();
    if present != age.is_some() || present != fresh_for.is_some() {
        return false;
    }
    if [age, fresh_for]
        .into_iter()
        .flatten()
        .any(|value| value.nanos >= 1_000_000_000)
    {
        return false;
    }
    let status = report.status.as_known();
    match status {
        Some(pb::QuotaStatus::Ready) if !present => return false,
        Some(pb::QuotaStatus::Unsupported | pb::QuotaStatus::Unavailable) if present => {
            return false;
        }
        Some(
            pb::QuotaStatus::Ready | pb::QuotaStatus::Unsupported | pb::QuotaStatus::Unavailable,
        ) => {}
        // Failed, or a status read as failed.
        _ if present && fresh_for.is_some_and(|fresh| fresh.seconds != 0 || fresh.nanos != 0) => {
            return false;
        }
        _ => {}
    }
    if !matches!(
        status,
        Some(pb::QuotaStatus::Ready | pb::QuotaStatus::Unsupported)
    ) && let Some(error) = report.error.as_option()
    {
        if too_long(error.detail.as_deref()) {
            return false;
        }
        if present
            && matches!(
                error.kind.as_known(),
                Some(
                    pb::QuotaErrorKind::AuthenticationRequired
                        | pb::QuotaErrorKind::PermissionDenied
                )
            )
        {
            return false;
        }
    }
    snapshot.is_none_or(|snapshot| {
        timestamp(&snapshot.observed_at).is_some()
            && snapshot.meters.len() <= MAX_METERS
            && snapshot.meters.iter().all(valid_meter)
    })
}

fn valid_meter(meter: &pb::QuotaMeter) -> bool {
    if [
        &meter.id,
        &meter.source_label,
        &meter.source_group_label,
        &meter.source_window_label,
    ]
    .into_iter()
    .any(|value| too_long(value.as_deref()))
    {
        return false;
    }
    if meter.source_scope_labels.len() > MAX_SCOPE_LABELS
        || meter
            .source_scope_labels
            .iter()
            .any(|label| label.len() > MAX_TEXT_BYTES)
        || meter.id.as_ref().is_some_and(String::is_empty)
        || meter
            .duration
            .as_option()
            .is_some_and(|value| value.nanos >= 1_000_000_000)
    {
        return false;
    }
    if let Some(quota_applicability::Kind::Models(models)) = meter
        .applicability
        .as_option()
        .and_then(|applicability| applicability.kind.as_ref())
        && (models.ids.is_empty()
            || models.ids.len() > MAX_MODEL_IDS
            || models
                .ids
                .iter()
                .any(|id| id.is_empty() || id.len() > MAX_TEXT_BYTES))
    {
        return false;
    }
    match measure(meter) {
        Some(quota_measure::Kind::UsedFraction(value)) if !value.is_finite() || *value < 0.0 => {
            return false;
        }
        Some(quota_measure::Kind::RemainingAmount(amount)) if too_long(amount.unit.as_deref()) => {
            return false;
        }
        _ => {}
    }
    !matches!(
        meter.source_severity.as_option().and_then(|severity| severity.kind.as_ref()),
        Some(quota_source_severity::Kind::Other(value)) if value.len() > MAX_TEXT_BYTES
    )
}

fn too_long(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.len() > MAX_TEXT_BYTES)
}

fn literal(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_control()
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

fn wrap(lines: Rows, width: u16) -> Vec<(String, Style)> {
    let width = width.max(1) as usize;
    let mut out = Vec::new();
    for (line, style) in lines.0 {
        let mut current = String::new();
        let mut used = 0;
        for grapheme in line.graphemes(true) {
            let size = grapheme.width();
            if used + size > width && !current.is_empty() {
                out.push((std::mem::take(&mut current), style));
                used = 0;
            }
            current.push_str(grapheme);
            used += size;
        }
        out.push((current, style));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use std::future::Future;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const EPOCH: &str = "1970-01-01T00:00:00Z";

    fn meter() -> pb::QuotaMeter {
        pb::QuotaMeter {
            measure: pb::QuotaMeasure {
                kind: Some(quota_measure::Kind::Unknown(Box::default())),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
    }

    fn fraction(used: f64) -> pb::QuotaMeasure {
        pb::QuotaMeasure {
            kind: Some(quota_measure::Kind::UsedFraction(used)),
            ..Default::default()
        }
    }

    fn seconds(seconds: u64) -> pb::QuotaDuration {
        pb::QuotaDuration {
            seconds,
            ..Default::default()
        }
    }

    fn known(known: pb::quota_source_severity::Known) -> pb::QuotaSourceSeverity {
        pb::QuotaSourceSeverity {
            kind: Some(quota_source_severity::Kind::Known(known.into())),
            ..Default::default()
        }
    }

    fn other(text: &str) -> pb::QuotaSourceSeverity {
        pb::QuotaSourceSeverity {
            kind: Some(quota_source_severity::Kind::Other(text.into())),
            ..Default::default()
        }
    }

    fn models(ids: &[&str]) -> pb::QuotaApplicability {
        pb::QuotaApplicability {
            kind: Some(quota_applicability::Kind::Models(Box::new(
                pb::QuotaModelIds {
                    ids: ids.iter().map(|id| id.to_string()).collect(),
                    ..Default::default()
                },
            ))),
            ..Default::default()
        }
    }

    fn all_models() -> pb::QuotaApplicability {
        pb::QuotaApplicability {
            kind: Some(quota_applicability::Kind::AllModels(Box::default())),
            ..Default::default()
        }
    }

    fn ready(meters: Vec<pb::QuotaMeter>, age: u64, fresh_for: u64) -> pb::QuotaReport {
        pb::QuotaReport {
            status: pb::QuotaStatus::Ready.into(),
            snapshot: pb::QuotaSnapshot {
                observed_at: EPOCH.into(),
                meters,
                ..Default::default()
            }
            .into(),
            age: seconds(age).into(),
            fresh_for: seconds(fresh_for).into(),
            ..Default::default()
        }
    }

    fn unavailable(kind: pb::QuotaErrorKind) -> pb::QuotaReport {
        pb::QuotaReport {
            status: pb::QuotaStatus::Unavailable.into(),
            error: pb::QuotaError {
                kind: kind.into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
    }

    fn report() -> pb::QuotaReport {
        let mut shared = meter();
        shared.source_label = Some("Shared allowance".into());
        shared.source_scope_labels = vec!["model-a family".into()];
        shared.source_window_label = Some("arbitrary window".into());
        shared.measure = fraction(0.25).into();
        shared.duration = seconds(301).into();
        shared.resets_at = Some("2027-01-15T08:00:00Z".into());
        let mut exact = meter();
        exact.source_label = Some("Exact allowance".into());
        exact.applicability = models(&["model-a"]).into();
        exact.measure = pb::QuotaMeasure {
            kind: Some(quota_measure::Kind::RemainingAmount(Box::new(
                pb::QuotaRemainingAmount {
                    value: 9_007_199_254_740_993,
                    unit: None,
                    ..Default::default()
                },
            ))),
            ..Default::default()
        }
        .into();
        let mut status = meter();
        status.allowed = Some(false);
        status.limit_reached = Some(true);
        status.disabled = Some(true);
        ready(vec![shared, exact, status], 9, 2)
    }

    /// One provider's scripted quota reads, counted.
    #[derive(Default)]
    struct Source {
        replies: Mutex<std::collections::VecDeque<Reply>>,
        calls: AtomicUsize,
        active: Arc<AtomicUsize>,
        cancelled: Arc<AtomicUsize>,
    }

    enum Reply {
        Now(Box<pb::QuotaReport>),
        Held(tokio::sync::oneshot::Receiver<pb::QuotaReport>),
        /// The host could not reach the provider's quota source.
        Unreachable,
    }

    /// Ends a held read; `false` when its reader already gave up.
    struct Held(tokio::sync::oneshot::Sender<pb::QuotaReport>);

    impl Held {
        fn complete(self, report: pb::QuotaReport) -> bool {
            self.0.send(report).is_ok()
        }
    }

    impl Source {
        fn push(&self, report: pb::QuotaReport) {
            self.replies
                .lock()
                .unwrap()
                .push_back(Reply::Now(Box::new(report)));
        }
        fn push_unreachable(&self) {
            self.replies.lock().unwrap().push_back(Reply::Unreachable);
        }
        fn push_held(&self) -> Held {
            let (complete, wait) = tokio::sync::oneshot::channel();
            self.replies.lock().unwrap().push_back(Reply::Held(wait));
            Held(complete)
        }
        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
        fn active_count(&self) -> usize {
            self.active.load(Ordering::SeqCst)
        }
        /// Reads dropped before they completed.
        fn drop_count(&self) -> usize {
            self.cancelled.load(Ordering::SeqCst)
        }
    }

    struct Guard {
        active: Arc<AtomicUsize>,
        cancelled: Arc<AtomicUsize>,
        completed: bool,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            self.active.fetch_sub(1, Ordering::SeqCst);
            if !self.completed {
                self.cancelled.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// The host's providers, each with its scripted quota.
    struct Fake(Vec<(ProviderId, Arc<Source>)>);

    fn fake(sources: &[(&ProviderId, &Arc<Source>)]) -> Arc<dyn Providers> {
        Arc::new(Fake(
            sources
                .iter()
                .map(|(id, source)| ((*id).clone(), (*source).clone()))
                .collect(),
        ))
    }

    fn fake_of(source: &Arc<Source>) -> Arc<dyn Providers> {
        fake(&[(&scripted(), source)])
    }

    fn scripted() -> ProviderId {
        ProviderId::new("scripted-quota", "default")
    }

    impl Providers for Fake {
        fn list(&self) -> pb::ListProvidersResponse {
            pb::ListProvidersResponse {
                providers: self
                    .0
                    .iter()
                    .map(|(id, _)| pb::Provider {
                        id: pb::ProviderIdentity {
                            r#type: id.kind.clone(),
                            name: id.name.clone(),
                            ..Default::default()
                        }
                        .into(),
                        available: true,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }
        }
        fn refresh(&self) -> BoxFuture<'static, anyhow::Result<pb::ListProvidersResponse>> {
            let list = self.list();
            Box::pin(async move { Ok(list) })
        }
        fn model_info(
            &self,
            _: &ProviderId,
            _: &str,
        ) -> BoxFuture<'static, anyhow::Result<pb::GetModelInfoResponse>> {
            Box::pin(async { anyhow::bail!("no catalog here") })
        }
        fn quota(
            &self,
            provider: &ProviderId,
            _: bool,
        ) -> BoxFuture<'static, anyhow::Result<pb::GetProviderQuotaResponse>> {
            let source = self
                .0
                .iter()
                .find(|(id, _)| id == provider)
                .map(|(_, source)| source.clone())
                .expect("a listed provider");
            source.calls.fetch_add(1, Ordering::SeqCst);
            source.active.fetch_add(1, Ordering::SeqCst);
            let guard = Guard {
                active: source.active.clone(),
                cancelled: source.cancelled.clone(),
                completed: false,
            };
            let reply = source.replies.lock().unwrap().pop_front();
            Box::pin(async move {
                // The whole guard, not only its flag: dropping the read drops it.
                let mut guard = guard;
                let report = match reply {
                    Some(Reply::Unreachable) => {
                        guard.completed = true;
                        anyhow::bail!("the host could not reach the quota source");
                    }
                    Some(Reply::Now(report)) => *report,
                    Some(Reply::Held(wait)) => wait
                        .await
                        .unwrap_or_else(|_| unavailable(pb::QuotaErrorKind::NoData)),
                    None => unavailable(pb::QuotaErrorKind::NoData),
                };
                guard.completed = true;
                Ok(pb::GetProviderQuotaResponse {
                    report: report.into(),
                    ..Default::default()
                })
            })
        }
        fn start_login(
            &self,
            _: &ProviderId,
        ) -> futures_util::stream::BoxStream<'static, anyhow::Result<pb::StartProviderLoginResponse>>
        {
            Box::pin(futures_util::stream::empty())
        }
        fn submit_login(
            &self,
            _: String,
            _: String,
        ) -> BoxFuture<'static, anyhow::Result<pb::SubmitProviderLoginResponse>> {
            Box::pin(async { anyhow::bail!("no sign-in here") })
        }
    }

    fn pane_with(report: pb::QuotaReport) -> Pane {
        let mut pane = Pane {
            focus: Some(Focus {
                provider: ProviderId::new("fake", "default"),
            }),
            ..Default::default()
        };
        pane.reports.insert(
            ProviderId::new("fake", "default"),
            Observation {
                report,
                received: Instant::now(),
            },
        );
        pane
    }

    fn screen(pane: &Pane, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| pane.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn quota_action_is_discoverable_without_changing_selected_rows_at_every_picker_level() {
        use crossterm::event::KeyCode;
        for width in [32, 120] {
            for depth in 0..3 {
                let provider = ProviderId::new("fake", "default");
                let mut picker = crate::picker::Picker::new(vec![provider.clone()], &provider);
                picker.set_models(&provider, vec!["model-a".into(), "model-b".into()]);
                for _ in 0..depth {
                    picker.key(KeyCode::Enter);
                }
                let mut terminal = Terminal::new(TestBackend::new(width, 14)).unwrap();
                terminal
                    .draw(|frame| crate::view::picker_panel(frame, &picker))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let text = (0..14)
                    .map(|y| {
                        (0..width)
                            .map(|x| buffer[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(text.contains("u quota"));
                assert!(text.contains('❯'), "selected row keeps its marker");
                assert_eq!(picker.cursor(), 0);
                assert_eq!(
                    picker.key(KeyCode::Char('q')),
                    crate::picker::Outcome::Close
                );
            }
        }
    }

    #[test]
    fn same_kind_instances_keep_cached_reports_and_visible_focus_separate() {
        let personal = ProviderId::new("fake", "personal");
        let work = ProviderId::new("fake", "work");
        let mut pane = Pane {
            focus: Some(Focus {
                provider: personal.clone(),
            }),
            ..Default::default()
        };
        pane.reports.insert(
            personal.clone(),
            Observation {
                report: unsupported(),
                received: Instant::now(),
            },
        );
        pane.reports.insert(
            work.clone(),
            Observation {
                report: report(),
                received: Instant::now(),
            },
        );
        assert_eq!(pane.reports.len(), 2);
        let text = screen(&pane, 120, 45);
        assert!(text.contains("fake / personal"));
        assert!(text.contains("Not supported by this provider"));
        assert!(!text.contains("Shared allowance"));

        pane.focus = Some(Focus { provider: work });
        let text = screen(&pane, 120, 45);
        assert!(text.contains("fake / work"));
        assert!(text.contains("Shared allowance"));
        assert!(!text.contains("Not supported by this provider"));
        assert_eq!(pane.reports.len(), 2);
    }

    #[test]
    fn all_provider_meters_keep_source_order_and_amounts_are_lossless_without_mapping_chatter() {
        let pane = pane_with(report());
        let text = screen(&pane, 120, 45);
        assert!(text.contains("Exact allowance"));
        assert!(text.contains("9007199254740993 remaining (unit not supplied)"));
        assert!(text.find("Shared allowance").unwrap() < text.find("Exact allowance").unwrap());
        assert!(!text.contains("mapping"));
        assert!(!text.contains("applicable"));
        assert!(!text.contains("exact models:"));
        assert!(text.contains("75% remaining"));
        assert!(text.contains("duration: 5m1s"));
        assert!(text.contains("2027-01-15T08:00:00Z"));
        assert!(text.contains("Allowance status"));
        assert!(!text.contains("usage unknown"));
        assert!(text.contains("access denied"));
        assert!(text.contains("limit reached"));
        assert!(text.contains("Allowance inactive"));
        assert!(!text.contains("bucket"));
        assert!(!text.contains("enabled"));
        assert!(!text.contains("model unavailable"));
    }

    #[test]
    fn narrow_screen_wraps_and_selected_detail_scrolls_without_losing_amount() {
        let mut pane = pane_with(report());
        let text = screen(&pane, 32, 24);
        assert!(text.contains("Subscription quota"));
        assert!(text.contains("Shared allowance"));
        pane.scroll = 12;
        let text = screen(&pane, 32, 24);
        assert!(text.contains("9007199254740993"));
    }

    #[test]
    fn four_remaining_labeled_rows_use_remaining_bars_without_internal_chatter() {
        let mut meters = Vec::new();
        for (index, (label, used)) in [
            ("Gemini remaining (five hour)", 0.253),
            ("Gemini remaining (weekly)", 0.103),
            ("Claude/GPT remaining (five hour)", 1.0),
            ("Claude/GPT remaining (weekly)", 0.0),
        ]
        .into_iter()
        .enumerate()
        {
            let mut meter = meter();
            meter.source_label = Some(label.into());
            meter.source_group_label = Some("Shared provider group".into());
            meter.source_scope_labels = vec!["Chat allowance".into()];
            meter.measure = fraction(used).into();
            meter.disabled = Some(false);
            meter.source_primary = Some(index == 0);
            meter.source_severity = known(pb::quota_source_severity::Known::Normal).into();
            if index == 1 {
                meter.applicability = models(&["model-a"]).into();
            }
            if index == 2 {
                meter.applicability = all_models().into();
            }
            meters.push(meter);
        }
        let pane = pane_with(ready(meters, 0, 60));
        let text = screen(&pane, 120, 50);
        assert!(text.contains("[█████████░░░] 74.7% remaining"));
        assert!(text.contains("[███████████░] 89.7% remaining"));
        assert!(text.contains("[░░░░░░░░░░░░] 0% remaining"));
        assert!(text.contains("[████████████] 100% remaining"));
        let positions = [
            "Gemini remaining (five hour)",
            "Gemini remaining (weekly)",
            "Claude/GPT remaining (five hour)",
            "Claude/GPT remaining (weekly)",
        ]
        .map(|label| text.find(label).unwrap());
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(text.contains("Group: Shared provider group"));
        assert!(text.contains("Scope: Chat allowance"));
        for absent in [
            "% used",
            "mapping",
            "applicable",
            "bucket",
            "enabled",
            "source primary",
            "source severity",
            "Status: normal",
        ] {
            assert!(!text.contains(absent), "unexpected boilerplate: {absent}");
        }
    }

    #[test]
    fn useful_source_labels_and_exceptional_status_replace_debug_metadata() {
        let mut meter = meter();
        meter.source_label = Some("  ".into());
        meter.source_window_label = Some("seven_day_window".into());
        meter.source_group_label = Some("seven_day_window".into());
        meter.duration = seconds(301).into();
        meter.source_primary = Some(true);
        meter.source_severity = known(pb::quota_source_severity::Known::Warning).into();
        let mut rows = Rows::default();
        meter_lines(&mut rows, &meter, 0);
        let text = wrap(rows, 120)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.starts_with("\nSeven day window\n"));
        assert!(!text.contains("Group:"));
        assert!(!text.contains("window:"));
        assert!(text.contains("Status: warning"));
        assert!(!text.contains("source primary"));
        meter.source_label = Some("Reported allowance".into());
        meter.source_window_label = Some("Reported allowance".into());
        meter.source_group_label = Some("Reported allowance".into());
        meter.source_severity = other("<b>odd</b>\u{1b}[31m").into();
        let mut rows = Rows::default();
        meter_lines(&mut rows, &meter, 0);
        let text = wrap(rows, 120)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches("Reported allowance").count(), 1);
        assert!(text.contains("Status: <b>odd</b>\\u{1b}[31m"));
        assert!(!text.contains('\u{1b}'));
    }

    #[test]
    fn status_only_rows_keep_independent_flags_without_fake_unknown_quantities() {
        for (allowed, reached) in [(true, false), (false, true), (true, true), (false, false)] {
            let mut meter = meter();
            meter.allowed = Some(allowed);
            meter.limit_reached = Some(reached);
            meter.source_window_label = Some(" \t ".into());
            let mut rows = Rows::default();
            meter_lines(&mut rows, &meter, 0);
            let text = wrap(rows, 120)
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.starts_with("\nAllowance status\n"));
            assert!(!text.contains("usage unknown"));
            assert!(!text.contains('█'));
            assert!(!text.contains('░'));
            assert!(text.contains(if allowed {
                "access allowed"
            } else {
                "access denied"
            }));
            assert!(text.contains(if reached {
                "limit reached"
            } else {
                "limit not reached"
            }));
            meter.source_label = Some("Reported permission".into());
            let mut rows = Rows::default();
            meter_lines(&mut rows, &meter, 0);
            assert_eq!(rows.0[1].0, "Reported permission");
        }
        let mut parent = meter();
        parent.allowed = Some(true);
        parent.limit_reached = Some(false);
        let mut window = meter();
        window.duration = seconds(604_800).into();
        window.measure = fraction(0.0).into();
        let pane = pane_with(ready(vec![parent, window], 0, 60));
        let text = screen(&pane, 120, 24);
        assert!(text.find("Allowance status").unwrap() < text.find("7d window").unwrap());
        assert!(text.contains("[████████████] 100% remaining"));
        assert!(!text.contains("usage unknown"));
    }

    #[test]
    fn unknown_windows_and_unclassified_rows_still_show_unknown_quantities() {
        for variant in 0..7 {
            let mut meter = meter();
            match variant {
                0 => {
                    meter.allowed = Some(false);
                    meter.source_window_label = Some("short_window".into());
                }
                1 => {
                    meter.limit_reached = Some(true);
                    meter.duration = seconds(1).into();
                }
                2 => {
                    meter.disabled = Some(true);
                    meter.resets_at = Some(EPOCH.into());
                }
                3 => {
                    meter.disabled = Some(false);
                }
                4 => {
                    meter.source_primary = Some(true);
                }
                5 => {
                    meter.source_severity = known(pb::quota_source_severity::Known::Normal).into();
                }
                _ => {}
            }
            let mut rows = Rows::default();
            meter_lines(&mut rows, &meter, 0);
            let text = wrap(rows, 120)
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("usage unknown"), "variant {variant}");
            assert!(!text.contains("Allowance status"), "variant {variant}");
        }
        let mut inactive = meter();
        inactive.disabled = Some(true);
        let mut rows = Rows::default();
        meter_lines(&mut rows, &inactive, 0);
        let text = wrap(rows, 120)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Allowance status"));
        assert!(text.contains("Allowance inactive"));
        assert!(!text.contains("usage unknown"));
    }

    #[test]
    fn blank_context_is_omitted_but_nonblank_scopes_remain_separate_even_when_identical() {
        let mut meter = meter();
        meter.source_label = Some("Same label".into());
        meter.source_group_label = Some(" \t\n ".into());
        meter.source_scope_labels = vec![
            "".into(),
            " \t\n ".into(),
            "Same label".into(),
            "Same label".into(),
            " Other scope ".into(),
        ];
        let mut rows = Rows::default();
        meter_lines(&mut rows, &meter, 0);
        let text = wrap(rows, 120)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("Group:"));
        assert_eq!(text.matches("Scope:").count(), 3);
        assert_eq!(text.matches("Scope: Same label").count(), 2);
        assert!(text.contains("Scope:  Other scope "));
    }

    #[test]
    fn source_controls_and_markup_are_inert_in_every_detail_field() {
        let mut report = report();
        let meter = &mut report.snapshot.as_option_mut().unwrap().meters[0];
        let hostile = "<b>literal</b>\u{1b}[2J\r\n\t\u{7}\u{202e}host";
        meter.source_label = Some(hostile.into());
        meter.source_group_label = Some(hostile.into());
        meter.source_scope_labels = vec![hostile.into(), "another scope".into()];
        meter.source_window_label = Some(hostile.into());
        meter.source_severity = other(hostile).into();
        let pane = pane_with(report);
        let lines = pane.lines(120, Instant::now());
        let text = lines.join("\n");
        assert!(text.contains("<b>literal</b>"));
        assert!(!text.contains('\u{1b}'));
        assert!(!text.contains('\r'));
        assert!(!text.contains('\u{7}'));
        assert!(!text.contains('\u{202e}'));
    }

    #[test]
    fn source_labels_cannot_impersonate_frontend_status_styles_even_when_wrapped() {
        for source in [
            "Refresh failed: malicious label",
            "stale · malicious label",
            "Known applicable source label",
            "Other provider scopes source label",
        ] {
            let mut report = report();
            report.snapshot.as_option_mut().unwrap().meters[0].source_label = Some(source.into());
            let pane = pane_with(report);
            for width in [20, 120] {
                let rows = pane.rows(width, Instant::now());
                let prefix = source
                    .graphemes(true)
                    .take(width as usize)
                    .collect::<String>();
                let (_, style) = rows.iter().rev().find(|(text, _)| text == &prefix).unwrap();
                assert_eq!(
                    *style,
                    Style::default(),
                    "source metadata must not select semantic style"
                );
            }
        }
    }

    #[test]
    fn disabled_fraction_keeps_factual_percentage_without_bar_and_overage_is_not_clamped() {
        let mut meter = meter();
        meter.measure = fraction(1.25).into();
        meter.disabled = Some(true);
        let mut rows = Rows::default();
        meter_lines(&mut rows, &meter, 0);
        let text = wrap(rows, 120)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("0% remaining · 25% over limit"));
        assert!(text.contains("Allowance inactive"));
        assert!(!text.contains("bucket"));
        assert!(!text.contains('█'));
        assert!(!text.contains('░'));
        meter.disabled = None;
        let mut rows = Rows::default();
        meter_lines(&mut rows, &meter, 0);
        let text = wrap(rows, 120)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("[░░░░░░░░░░░░] 0% remaining · 25% over limit"));
    }

    #[tokio::test(start_paused = true)]
    async fn monotonic_age_expires_without_fetching_or_regenerating_usage() {
        let pane = pane_with(report());
        tokio::time::advance(Duration::from_secs(3)).await;
        let text = pane.lines(120, Instant::now()).join("\n");
        assert!(text.contains("stale · age 12s"));
        assert!(text.contains("75% remaining"));
        assert!(!text.contains("100% remaining"));
    }

    #[tokio::test]
    async fn held_read_keeps_keys_responsive_and_close_cancels_without_selection_effects() {
        let fake = Arc::new(Source::default());
        let held = fake.push_held();
        let providers = fake_of(&fake);
        let mut pane = Pane::default();
        let provider = scripted();
        let mut picker = crate::picker::Picker::new(vec![provider.clone()], &provider);
        picker.set_models(&provider, vec!["model-a".into(), "model-b".into()]);
        let (provider, _) = picker.quota_focus().unwrap();
        pane.open(&providers, provider);
        assert_eq!(
            fake.call_count(),
            0,
            "opening owns a lazy independent future"
        );
        {
            let mut next = Box::pin(pane.next());
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(next.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
        }
        assert_eq!(fake.call_count(), 1);
        assert_eq!(fake.active_count(), 1);
        pane.key(KeyCode::Down, &providers);
        pane.key(KeyCode::Char('r'), &providers);
        assert_eq!(fake.call_count(), 1, "refresh while loading adds no read");
        assert!(screen(&pane, 80, 24).contains("Loading quota"));
        pane.key(KeyCode::Esc, &providers);
        assert!(!pane.is_open());
        assert_eq!(fake.drop_count(), 1);
        assert_eq!(fake.active_count(), 0);
        assert!(
            !held.complete(report()),
            "cancelled read cannot publish a late result"
        );
        assert_eq!(picker.rows(), ["scripted-quota"]);
        picker.key(KeyCode::Enter);
        picker.key(KeyCode::Down);
        picker.key(KeyCode::Enter);
        assert!(
            matches!(picker.key(KeyCode::Enter), crate::picker::Outcome::Pick { model, .. } if model == "model-b")
        );
        assert_eq!(
            fake.call_count(),
            1,
            "model and effort keys do not fetch quota"
        );
    }

    /// A read the host could not answer is the source not being reached:
    /// said so, never mistaken for a provider without quota.
    #[tokio::test]
    async fn an_unreachable_source_is_a_transport_failure_not_an_unsupported_report() {
        let fake = Arc::new(Source::default());
        let providers = fake_of(&fake);
        let mut pane = Pane::default();
        fake.push_unreachable();
        pane.open(&providers, scripted());
        let completion = pane.next().await;
        pane.accept(completion);
        assert_eq!(fake.call_count(), 1);
        assert_eq!(
            pane.reports[&scripted()].report,
            failed(pb::QuotaErrorKind::Transport)
        );
        let text = pane.lines(120, Instant::now()).join("\n");
        assert!(text.contains("source could not be reached"), "{text}");
        assert!(!text.contains("Not supported"), "{text}");
        assert!(screen(&pane, 120, 20).contains("source could not be reached"));
    }

    #[tokio::test]
    async fn explicit_refresh_replaces_entire_snapshot_and_redraws_do_not_fetch() {
        let fake = Arc::new(Source::default());
        let providers = fake_of(&fake);
        let mut pane = Pane::default();
        let mut retained = report();
        retained.status = pb::QuotaStatus::Failed.into();
        retained.error = pb::QuotaError {
            kind: pb::QuotaErrorKind::RateLimited.into(),
            retry_at: Some("2027-01-15T08:00:00Z".into()),
            ..Default::default()
        }
        .into();
        retained.fresh_for = seconds(0).into();
        for report in [
            report(),
            unsupported(),
            unavailable(pb::QuotaErrorKind::NoData),
            unavailable(pb::QuotaErrorKind::AuthenticationRequired),
            failed(pb::QuotaErrorKind::Timeout),
            retained,
        ] {
            assert!(valid(&report));
            fake.push(report);
            if pane.is_open() {
                pane.key(KeyCode::Char('r'), &providers);
            } else {
                pane.open(&providers, scripted());
            }
            let result = pane.next().await;
            pane.accept(result);
            let count = fake.call_count();
            for width in [24, 80, 140] {
                screen(&pane, width, 50);
                pane.key(KeyCode::Down, &providers);
                pane.key(KeyCode::Up, &providers);
            }
            assert_eq!(fake.call_count(), count);
        }
        fake.push(ready(vec![], 0, 60));
        pane.key(KeyCode::Char('r'), &providers);
        let completion = pane.next().await;
        pane.accept(completion);
        let text = pane.lines(120, Instant::now()).join("\n");
        assert!(text.contains("No reported meters"));
        assert!(
            !text.contains("Shared group"),
            "new observations replace rather than merge"
        );
    }

    #[tokio::test]
    async fn provider_switch_and_old_completion_cannot_overwrite_focus() {
        let fake = Arc::new(Source::default());
        let held = fake.push_held();
        let providers = fake_of(&fake);
        let mut pane = Pane::default();
        pane.open(&providers, scripted());
        {
            let mut next = Box::pin(pane.next());
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(next.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
        }
        let old_epoch = pane.epoch;
        pane.open(&providers, ProviderId::new("other-provider", "default"));
        assert_eq!(fake.drop_count(), 1);
        assert!(!held.complete(report()));
        pane.accept(Completion {
            epoch: old_epoch,
            provider: scripted(),
            report: report(),
        });
        assert!(pane.reports.is_empty());
        assert_eq!(
            pane.focus.as_ref().unwrap().provider,
            ProviderId::new("other-provider", "default")
        );
        fake.push(report());
        pane.open(&providers, scripted());
        let completed = pane.next().await;
        pane.accept(completed);
        let current = pane.reports[&scripted()].report.clone();
        pane.accept(Completion {
            epoch: old_epoch,
            provider: scripted(),
            report: unsupported(),
        });
        assert_eq!(pane.reports[&scripted()].report, current);
    }

    #[tokio::test]
    async fn same_kind_instance_reads_and_completions_stay_scoped_to_the_selected_instance() {
        let personal = ProviderId::new("scripted-quota", "personal");
        let work = ProviderId::new("scripted-quota", "work");
        let personal_source = Arc::new(Source::default());
        let work_source = Arc::new(Source::default());
        personal_source.push(report());
        let held = work_source.push_held();
        let providers = fake(&[(&personal, &personal_source), (&work, &work_source)]);
        let mut picker =
            crate::picker::Picker::new(vec![personal.clone(), work.clone()], &personal);
        picker.set_models(&personal, vec!["model-a".into()]);
        picker.set_models(&work, vec!["model-a".into()]);
        assert_eq!(picker.quota_focus(), Some((personal.clone(), None)));

        let mut pane = Pane::default();
        pane.open(&providers, picker.quota_focus().unwrap().0);
        let completion = pane.next().await;
        assert_eq!(completion.provider, personal);
        pane.accept(completion);
        assert_eq!(personal_source.call_count(), 1);
        assert_eq!(work_source.call_count(), 0);
        assert!(pane.reports.contains_key(&personal));
        assert!(!pane.reports.contains_key(&work));
        assert!(screen(&pane, 120, 45).contains("scripted-quota / personal"));

        picker.key(KeyCode::Down);
        assert_eq!(picker.quota_focus(), Some((work.clone(), None)));
        picker.key(KeyCode::Enter);
        assert_eq!(
            picker.quota_focus(),
            Some((work.clone(), Some("model-a".into())))
        );
        pane.open(&providers, picker.quota_focus().unwrap().0);
        {
            let mut next = Box::pin(pane.next());
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(next.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
        }
        assert_eq!(personal_source.call_count(), 1);
        assert_eq!(work_source.call_count(), 1);
        // Matching the epoch alone is insufficient: a result belongs to an instance.
        pane.accept(Completion {
            epoch: pane.epoch,
            provider: personal.clone(),
            report: report(),
        });
        assert!(pane.is_loading());
        assert!(pane.reports.is_empty());
        assert_eq!(pane.focus.as_ref().unwrap().provider, work);
        let text = screen(&pane, 120, 45);
        assert!(text.contains("scripted-quota / work"));
        assert!(text.contains("Loading quota"));
        assert!(!text.contains("Shared allowance"));

        assert!(held.complete(unavailable(pb::QuotaErrorKind::PermissionDenied)));
        let completion = pane.next().await;
        assert_eq!(completion.provider, work);
        pane.accept(completion);
        assert_eq!(pane.reports.len(), 1);
        assert!(pane.reports.contains_key(&work));
        assert!(!pane.reports.contains_key(&personal));
        let text = pane.lines(120, Instant::now()).join("\n");
        assert!(text.contains("permission denied (quota only)"));
        assert!(!text.contains("Shared allowance"));
    }

    #[tokio::test]
    async fn reopen_and_refresh_hide_previous_account_data_until_provider_reverifies() {
        let fake = Arc::new(Source::default());
        let providers = fake_of(&fake);
        let mut pane = Pane::default();
        for reopen in [false, true] {
            fake.push(report());
            pane.open(&providers, scripted());
            let completion = pane.next().await;
            pane.accept(completion);
            assert!(
                pane.lines(120, Instant::now())
                    .join("\n")
                    .contains("Shared allowance")
            );
            let held = fake.push_held();
            if reopen {
                pane.key(KeyCode::Esc, &providers);
                pane.open(&providers, scripted());
            } else {
                pane.key(KeyCode::Char('r'), &providers);
            }
            {
                let mut next = Box::pin(pane.next());
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(next.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
            }
            let text = pane.lines(120, Instant::now()).join("\n");
            assert!(text.contains("Loading quota"));
            assert!(!text.contains("Shared allowance"));
            assert!(!text.contains("9007199254740993"));
            pane.key(KeyCode::Esc, &providers);
            assert!(!held.complete(report()));
        }
    }

    #[tokio::test]
    async fn dropping_picker_state_cancels_last_owned_read() {
        let fake = Arc::new(Source::default());
        let _held = fake.push_held();
        let providers = fake_of(&fake);
        let mut pane = Pane::default();
        pane.open(&providers, scripted());
        {
            let mut next = Box::pin(pane.next());
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(next.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
        }
        drop(pane);
        assert_eq!(fake.active_count(), 0);
        assert_eq!(fake.drop_count(), 1);
    }

    #[test]
    fn duration_labels_are_exact_without_calendar_alignment_inference() {
        for (duration, expected) in [
            (Duration::ZERO, "0s"),
            (Duration::from_secs(604_800), "7d"),
            (Duration::from_secs(18_001), "5h1s"),
            (Duration::new(901, 123_000_000), "15m1.123s"),
            (Duration::new(3_600, 1), "1h0.000000001s"),
            (Duration::new(0, 10), "0.00000001s"),
            (Duration::from_secs(90_061), "1d1h1m1s"),
        ] {
            assert_eq!(duration_label(duration), expected);
        }
        let mut meter = meter();
        meter.duration = seconds(604_800).into();
        let mut rows = Rows::default();
        meter_lines(&mut rows, &meter, 0);
        let text = wrap(rows, 120)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.starts_with("\n7d window\n"));
        assert!(text.contains("duration: 7d"));
        assert!(!text.contains("weekly"));
        assert!(!text.contains("calendar"));
        meter.source_label = Some("Source allowance".into());
        let mut rows = Rows::default();
        meter_lines(&mut rows, &meter, 0);
        assert_eq!(
            rows.0[1].0, "Source allowance",
            "source label remains primary when present"
        );
    }

    #[test]
    fn timestamps_preserve_absolute_utc_subsecond_and_pre_epoch_values() {
        assert_eq!(
            timestamp("2027-01-15T08:00:00.123456789Z").as_deref(),
            Some("2027-01-15T08:00:00.123456789Z")
        );
        assert_eq!(
            timestamp("1969-12-31T23:59:58.750Z").as_deref(),
            Some("1969-12-31T23:59:58.750Z")
        );
        assert_eq!(
            timestamp("2027-01-15T09:00:00+01:00").as_deref(),
            Some("2027-01-15T08:00:00Z"),
            "shown in UTC"
        );
        assert_eq!(timestamp("yesterday"), None);
    }

    #[test]
    fn known_empty_unsupported_no_data_and_failed_last_good_stay_distinct() {
        let empty = ready(vec![], 0, 60);
        assert!(
            pane_with(empty)
                .lines(120, Instant::now())
                .join("\n")
                .contains("No reported meters")
        );
        assert!(
            pane_with(unsupported())
                .lines(120, Instant::now())
                .join("\n")
                .contains("Not supported")
        );
        let no_data = unavailable(pb::QuotaErrorKind::NoData);
        assert!(
            pane_with(no_data)
                .lines(120, Instant::now())
                .join("\n")
                .contains("No quota data available")
        );
        let mut failed = report();
        failed.status = pb::QuotaStatus::Failed.into();
        failed.error = pb::QuotaError {
            kind: pb::QuotaErrorKind::Timeout.into(),
            ..Default::default()
        }
        .into();
        failed.fresh_for = seconds(0).into();
        let text = pane_with(failed).lines(120, Instant::now()).join("\n");
        assert!(text.contains("Refresh failed: timed out"));
        assert!(text.contains("stale · age 9s"));
        assert!(text.contains("75% remaining"));
    }
}
