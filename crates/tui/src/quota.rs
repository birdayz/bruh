//! Subscription-quota presentation and owned on-demand reads. Nothing here
//! changes catalogs, login, selection, or inference state.

use bruh_core::provider::{ProviderId, Providers, quota::*};
use crossterm::event::KeyCode;
use futures_util::future::BoxFuture;
use ratatui::{
    Frame,
    style::{Color, Style},
    text::Line,
    widgets::Paragraph,
};
use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};
use tokio::time::Instant;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

struct Focus {
    provider: ProviderId,
}

struct Observation {
    report: QuotaReport,
    received: Instant,
}

pub(crate) struct Completion {
    epoch: u64,
    provider: ProviderId,
    report: QuotaReport,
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

    pub(crate) fn open(&mut self, providers: &Providers, provider: ProviderId) {
        self.close();
        self.focus = Some(Focus { provider });
        self.start(providers, QuotaRefresh::IfStale);
    }

    fn start(&mut self, providers: &Providers, refresh: QuotaRefresh) {
        // Repeated refresh while loading is not a second request or waiter.
        if self.pending.is_some() {
            return;
        }
        let Some(focus) = &self.focus else {
            return;
        };
        let Some(source) = providers.get(&focus.provider).cloned() else {
            return;
        };
        self.epoch = self.epoch.wrapping_add(1);
        let epoch = self.epoch;
        let provider = focus.provider.clone();
        // Only the provider can reverify account continuity. Do not display a
        // previous receipt while its identity check/source read is pending.
        self.reports.remove(&provider);
        self.pending = Some(Box::pin(async move {
            let report = source.quota(refresh).await;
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
        let report = if completion.report.validate().is_ok() {
            completion.report
        } else {
            QuotaReport::failed(QuotaError::new(QuotaErrorKind::InvalidResponse), None)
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

    pub(crate) fn key(&mut self, code: KeyCode, providers: &Providers) -> Outcome {
        match code {
            KeyCode::Char('q') => {
                self.close();
                return Outcome::ClosePicker;
            }
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h' | 'u') => self.close(),
            KeyCode::Char('r') => self.start(providers, QuotaRefresh::Refresh),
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
        match &report.status {
            QuotaStatus::Unsupported => out.push("Not supported by this provider".into()),
            QuotaStatus::Unavailable(error) => {
                out.push(format!("Quota unavailable: {}", error_label(error)))
            }
            QuotaStatus::Failed(error) => out.styled(
                format!("Refresh failed: {}", error_label(error)),
                Style::default().fg(Color::Red),
            ),
            QuotaStatus::Ready => {}
        }
        if let QuotaStatus::Unavailable(error) | QuotaStatus::Failed(error) = &report.status
            && let Some(retry) = error.retry_at
        {
            out.push(format!("Retry after: {}", timestamp(retry)));
        }
        let Some(snapshot) = &report.snapshot else {
            return wrap(out, width);
        };
        let elapsed = now.saturating_duration_since(observation.received);
        let age = report.age.unwrap_or_default().saturating_add(elapsed);
        let fresh = report.fresh_for.unwrap_or_default().saturating_sub(elapsed);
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
        out.push(format!("Observed at: {}", timestamp(snapshot.observed_at)));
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

fn meter_lines(out: &mut Rows, meter: &QuotaMeter, index: usize) {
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
                    meter.duration.map_or_else(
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
        out.push(match &meter.measure {
            QuotaMeasure::UsedFraction(value) => {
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
            QuotaMeasure::RemainingAmount { value, unit } => match unit {
                Some(unit) => format!("  {value} {} remaining", literal(unit)),
                None => format!("  {value} remaining (unit not supplied)"),
            },
            QuotaMeasure::Unlimited => "  explicitly unlimited".into(),
            QuotaMeasure::Unknown => "  usage unknown".into(),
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
    if let Some(duration) = meter.duration {
        out.push(format!("  duration: {}", duration_label(duration)));
    }
    if let Some(reset) = meter.resets_at {
        out.push(format!("  resets at: {}", timestamp(reset)));
    }
    if let Some(severity) = &meter.source_severity {
        let text = match severity {
            QuotaSourceSeverity::Normal => None,
            QuotaSourceSeverity::Warning => Some("warning".into()),
            QuotaSourceSeverity::Critical => Some("critical".into()),
            QuotaSourceSeverity::Other(text) => (!text.trim().is_empty()).then(|| literal(text)),
        };
        if let Some(text) = text {
            out.push(format!("  Status: {text}"));
        }
    }
}

/// A parent permission/status observation is not a missing quantitative window.
fn is_status_only(meter: &QuotaMeter) -> bool {
    matches!(meter.measure, QuotaMeasure::Unknown)
        && (meter.allowed.is_some()
            || meter.limit_reached.is_some()
            || meter.disabled == Some(true))
        && meter
            .source_window_label
            .as_deref()
            .is_none_or(|window| window.trim().is_empty())
        && meter.duration.is_none()
        && meter.resets_at.is_none()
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

fn error_label(error: &QuotaError) -> &'static str {
    // Do not print arbitrary upstream diagnostics or banners as UI instructions.
    match error.kind {
        QuotaErrorKind::AuthenticationRequired => "authentication required (quota only)",
        QuotaErrorKind::PermissionDenied => "permission denied (quota only)",
        QuotaErrorKind::NoData => "No quota data available",
        QuotaErrorKind::RateLimited => "rate limited",
        QuotaErrorKind::Timeout => "timed out",
        QuotaErrorKind::Transport => "source could not be reached",
        QuotaErrorKind::InvalidResponse => "invalid source response",
    }
}

fn timestamp(time: SystemTime) -> String {
    let (seconds, nanos) = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(delta) => (i64::try_from(delta.as_secs()).ok(), delta.subsec_nanos()),
        Err(error) => {
            let delta = error.duration();
            let nanos = delta.subsec_nanos();
            let seconds = i64::try_from(delta.as_secs())
                .ok()
                .and_then(|seconds| seconds.checked_neg())
                .and_then(|seconds| seconds.checked_sub(i64::from(nanos != 0)));
            (seconds, if nanos == 0 { 0 } else { 1_000_000_000 - nanos })
        }
    };
    seconds
        .and_then(|seconds| chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, nanos))
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
        .unwrap_or_else(|| "timestamp outside display range".into())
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
    use bruh_core::provider::quota::{QuotaMeter, QuotaSnapshot};
    use ratatui::{Terminal, backend::TestBackend};
    use std::{
        future::Future,
        time::{Duration, UNIX_EPOCH},
    };

    fn report() -> QuotaReport {
        let mut shared = QuotaMeter::unknown();
        shared.source_label = Some("Shared allowance".into());
        shared.source_scope_labels = vec!["model-a family".into()];
        shared.source_window_label = Some("arbitrary window".into());
        shared.measure = QuotaMeasure::UsedFraction(0.25);
        shared.duration = Some(Duration::from_secs(301));
        shared.resets_at = Some(UNIX_EPOCH + Duration::from_secs(1_800_000_000));
        let mut exact = QuotaMeter::unknown();
        exact.source_label = Some("Exact allowance".into());
        exact.applicability = QuotaApplicability::Models(vec!["model-a".into()]);
        exact.measure = QuotaMeasure::RemainingAmount {
            value: 9_007_199_254_740_993,
            unit: None,
        };
        let mut status = QuotaMeter::unknown();
        status.allowed = Some(false);
        status.limit_reached = Some(true);
        status.disabled = Some(true);
        QuotaReport::ready(
            QuotaSnapshot {
                observed_at: UNIX_EPOCH,
                meters: vec![shared, exact, status],
            },
            Duration::from_secs(9),
            Duration::from_secs(2),
        )
    }

    fn pane_with(report: QuotaReport) -> Pane {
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
                report: QuotaReport::unsupported(),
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
            let mut meter = QuotaMeter::unknown();
            meter.source_label = Some(label.into());
            meter.source_group_label = Some("Shared provider group".into());
            meter.source_scope_labels = vec!["Chat allowance".into()];
            meter.measure = QuotaMeasure::UsedFraction(used);
            meter.disabled = Some(false);
            meter.source_primary = Some(index == 0);
            meter.source_severity = Some(QuotaSourceSeverity::Normal);
            if index == 1 {
                meter.applicability = QuotaApplicability::Models(vec!["model-a".into()]);
            }
            if index == 2 {
                meter.applicability = QuotaApplicability::AllModels;
            }
            meters.push(meter);
        }
        let pane = pane_with(QuotaReport::ready(
            QuotaSnapshot {
                observed_at: UNIX_EPOCH,
                meters,
            },
            Duration::ZERO,
            Duration::from_secs(60),
        ));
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
        let mut meter = QuotaMeter::unknown();
        meter.source_label = Some("  ".into());
        meter.source_window_label = Some("seven_day_window".into());
        meter.source_group_label = Some("seven_day_window".into());
        meter.duration = Some(Duration::from_secs(301));
        meter.source_primary = Some(true);
        meter.source_severity = Some(QuotaSourceSeverity::Warning);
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
        meter.source_severity = Some(QuotaSourceSeverity::Other("<b>odd</b>\u{1b}[31m".into()));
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
            let mut meter = QuotaMeter::unknown();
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
        let mut parent = QuotaMeter::unknown();
        parent.allowed = Some(true);
        parent.limit_reached = Some(false);
        let mut window = QuotaMeter::unknown();
        window.duration = Some(Duration::from_secs(604_800));
        window.measure = QuotaMeasure::UsedFraction(0.0);
        let pane = pane_with(QuotaReport::ready(
            QuotaSnapshot {
                observed_at: UNIX_EPOCH,
                meters: vec![parent, window],
            },
            Duration::ZERO,
            Duration::from_secs(60),
        ));
        let text = screen(&pane, 120, 24);
        assert!(text.find("Allowance status").unwrap() < text.find("7d window").unwrap());
        assert!(text.contains("[████████████] 100% remaining"));
        assert!(!text.contains("usage unknown"));
    }

    #[test]
    fn unknown_windows_and_unclassified_rows_still_show_unknown_quantities() {
        for variant in 0..7 {
            let mut meter = QuotaMeter::unknown();
            match variant {
                0 => {
                    meter.allowed = Some(false);
                    meter.source_window_label = Some("short_window".into());
                }
                1 => {
                    meter.limit_reached = Some(true);
                    meter.duration = Some(Duration::from_secs(1));
                }
                2 => {
                    meter.disabled = Some(true);
                    meter.resets_at = Some(UNIX_EPOCH);
                }
                3 => {
                    meter.disabled = Some(false);
                }
                4 => {
                    meter.source_primary = Some(true);
                }
                5 => {
                    meter.source_severity = Some(QuotaSourceSeverity::Normal);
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
        let mut inactive = QuotaMeter::unknown();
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
        let mut meter = QuotaMeter::unknown();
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
        let meter = &mut report.snapshot.as_mut().unwrap().meters[0];
        let hostile = "<b>literal</b>\u{1b}[2J\r\n\t\u{7}\u{202e}host";
        meter.source_label = Some(hostile.into());
        meter.source_group_label = Some(hostile.into());
        meter.source_scope_labels = vec![hostile.into(), "another scope".into()];
        meter.source_window_label = Some(hostile.into());
        meter.source_severity = Some(QuotaSourceSeverity::Other(hostile.into()));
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
            report.snapshot.as_mut().unwrap().meters[0].source_label = Some(source.into());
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
        let mut meter = QuotaMeter::unknown();
        meter.measure = QuotaMeasure::UsedFraction(1.25);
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
        use bruh_core::provider::quota_test_support::ScriptedQuotaProvider;
        use std::sync::Arc;
        let fake = Arc::new(ScriptedQuotaProvider::new());
        let held = fake.push_held();
        let mut providers = Providers::new();
        providers.register(fake.clone());
        let mut pane = Pane::default();
        let provider = ProviderId::new("scripted-quota", "default");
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

    #[tokio::test]
    async fn explicit_refresh_replaces_entire_snapshot_and_redraws_do_not_fetch() {
        use bruh_core::provider::quota_test_support::{
            ScriptedQuotaProvider, assert_report_contract, report_scenarios,
        };
        use std::sync::Arc;
        let fake = Arc::new(ScriptedQuotaProvider::new());
        let mut providers = Providers::new();
        providers.register(fake.clone());
        let mut pane = Pane::default();
        for report in report_scenarios() {
            assert_report_contract(&report);
            fake.push(report);
            if pane.is_open() {
                pane.key(KeyCode::Char('r'), &providers);
            } else {
                pane.open(&providers, ProviderId::new("scripted-quota", "default"));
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
        fake.push(QuotaReport::ready(
            QuotaSnapshot {
                observed_at: UNIX_EPOCH,
                meters: vec![],
            },
            Duration::ZERO,
            Duration::from_secs(60),
        ));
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
        use bruh_core::provider::quota_test_support::ScriptedQuotaProvider;
        use std::sync::Arc;
        let fake = Arc::new(ScriptedQuotaProvider::new());
        let held = fake.push_held();
        let mut providers = Providers::new();
        providers.register(fake.clone());
        let mut pane = Pane::default();
        pane.open(&providers, ProviderId::new("scripted-quota", "default"));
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
            provider: ProviderId::new("scripted-quota", "default"),
            report: report(),
        });
        assert!(pane.reports.is_empty());
        assert_eq!(
            pane.focus.as_ref().unwrap().provider,
            ProviderId::new("other-provider", "default")
        );
        fake.push(report());
        pane.open(&providers, ProviderId::new("scripted-quota", "default"));
        let completed = pane.next().await;
        pane.accept(completed);
        let current = pane.reports[&ProviderId::new("scripted-quota", "default")]
            .report
            .clone();
        pane.accept(Completion {
            epoch: old_epoch,
            provider: ProviderId::new("scripted-quota", "default"),
            report: QuotaReport::unsupported(),
        });
        assert_eq!(
            pane.reports[&ProviderId::new("scripted-quota", "default")].report,
            current
        );
    }

    #[tokio::test]
    async fn same_kind_instance_reads_and_completions_stay_scoped_to_the_selected_instance() {
        use bruh_core::provider::{Instance, quota_test_support::ScriptedQuotaProvider};
        use std::sync::Arc;

        let personal = ProviderId::new("scripted-quota", "personal");
        let work = ProviderId::new("scripted-quota", "work");
        let personal_source = Arc::new(ScriptedQuotaProvider::new());
        let work_source = Arc::new(ScriptedQuotaProvider::new());
        personal_source.push(report());
        let held = work_source.push_held();
        let mut providers = Providers::new();
        providers.register(Arc::new(Instance::new(
            personal.name.clone(),
            personal_source.clone(),
        )));
        providers.register(Arc::new(Instance::new(
            work.name.clone(),
            work_source.clone(),
        )));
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

        assert!(held.complete(QuotaReport::unavailable(QuotaError::new(
            QuotaErrorKind::PermissionDenied
        ))));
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
        use bruh_core::provider::quota_test_support::ScriptedQuotaProvider;
        use std::sync::Arc;
        let fake = Arc::new(ScriptedQuotaProvider::new());
        let mut providers = Providers::new();
        providers.register(fake.clone());
        let mut pane = Pane::default();
        for reopen in [false, true] {
            fake.push(report());
            pane.open(&providers, ProviderId::new("scripted-quota", "default"));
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
                pane.open(&providers, ProviderId::new("scripted-quota", "default"));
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
        use bruh_core::provider::quota_test_support::ScriptedQuotaProvider;
        use std::sync::Arc;
        let fake = Arc::new(ScriptedQuotaProvider::new());
        let _held = fake.push_held();
        let mut providers = Providers::new();
        providers.register(fake.clone());
        let mut pane = Pane::default();
        pane.open(&providers, ProviderId::new("scripted-quota", "default"));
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
        let mut meter = QuotaMeter::unknown();
        meter.duration = Some(Duration::from_secs(604_800));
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
            timestamp(UNIX_EPOCH + Duration::new(1_800_000_000, 123_456_789)),
            "2027-01-15T08:00:00.123456789Z"
        );
        assert_eq!(
            timestamp(UNIX_EPOCH - Duration::new(1, 250_000_000)),
            "1969-12-31T23:59:58.750Z"
        );
    }

    #[test]
    fn known_empty_unsupported_no_data_and_failed_last_good_stay_distinct() {
        let empty = QuotaReport::ready(
            QuotaSnapshot {
                observed_at: UNIX_EPOCH,
                meters: vec![],
            },
            Duration::ZERO,
            Duration::from_secs(60),
        );
        assert!(
            pane_with(empty)
                .lines(120, Instant::now())
                .join("\n")
                .contains("No reported meters")
        );
        assert!(
            pane_with(QuotaReport::unsupported())
                .lines(120, Instant::now())
                .join("\n")
                .contains("Not supported")
        );
        let no_data = QuotaReport::unavailable(QuotaError::new(QuotaErrorKind::NoData));
        assert!(
            pane_with(no_data)
                .lines(120, Instant::now())
                .join("\n")
                .contains("No quota data available")
        );
        let mut failed = report();
        failed.status = QuotaStatus::Failed(QuotaError::new(QuotaErrorKind::Timeout));
        failed.fresh_for = Some(Duration::ZERO);
        let text = pane_with(failed).lines(120, Instant::now()).join("\n");
        assert!(text.contains("Refresh failed: timed out"));
        assert!(text.contains("stale · age 9s"));
        assert!(text.contains("75% remaining"));
    }
}
