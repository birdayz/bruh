//! Data-only projection of provider quota observations onto the browser protocol.
//! No provider-specific policy, presentation, account identity, or cache lives here.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bruh_core::provider::quota as q;
use chrono::{DateTime, Datelike, SecondsFormat, Utc};

use crate::proto::bruh::web::v1 as pb;
use pb::__buffa::oneof::{quota_applicability, quota_measure, quota_source_severity};

/// Bound the complete JSON response too, not only individual source strings.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Invalid observations fail atomically; no partial inventory or unsafe error text.
pub fn response(report: q::QuotaReport) -> pb::GetProviderQuotaResponse {
    let mapped = report
        .validate()
        .map_err(|_| ())
        .and_then(|()| map_report(report));
    if let Ok(report) = mapped {
        let response = pb::GetProviderQuotaResponse {
            report: report.into(),
            ..Default::default()
        };
        if serde_json::to_writer(BoundedWriter(MAX_RESPONSE_BYTES), &response).is_ok() {
            return response;
        }
    }
    pb::GetProviderQuotaResponse {
        report: pb::QuotaReport {
            status: pb::QuotaStatus::Failed.into(),
            error: pb::QuotaError {
                kind: pb::QuotaErrorKind::InvalidResponse.into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    }
}

struct BoundedWriter(usize);
impl std::io::Write for BoundedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| std::io::Error::other("quota response bound"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn map_report(report: q::QuotaReport) -> Result<pb::QuotaReport, ()> {
    let (status, error) = match report.status {
        q::QuotaStatus::Ready => (pb::QuotaStatus::Ready, None),
        q::QuotaStatus::Unsupported => (pb::QuotaStatus::Unsupported, None),
        q::QuotaStatus::Unavailable(error) => {
            (pb::QuotaStatus::Unavailable, Some(map_error(error)?))
        }
        q::QuotaStatus::Failed(error) => (pb::QuotaStatus::Failed, Some(map_error(error)?)),
    };
    let snapshot = report
        .snapshot
        .map(|snapshot| -> Result<pb::QuotaSnapshot, ()> {
            Ok(pb::QuotaSnapshot {
                observed_at: timestamp(snapshot.observed_at)?,
                meters: snapshot
                    .meters
                    .into_iter()
                    .map(map_meter)
                    .collect::<Result<_, ()>>()?,
                ..Default::default()
            })
        })
        .transpose()?;
    Ok(pb::QuotaReport {
        status: status.into(),
        error: error.into(),
        snapshot: snapshot.into(),
        age: report.age.map(duration).into(),
        fresh_for: report.fresh_for.map(duration).into(),
        ..Default::default()
    })
}

fn map_error(error: q::QuotaError) -> Result<pb::QuotaError, ()> {
    let kind = match error.kind {
        q::QuotaErrorKind::AuthenticationRequired => pb::QuotaErrorKind::AuthenticationRequired,
        q::QuotaErrorKind::PermissionDenied => pb::QuotaErrorKind::PermissionDenied,
        q::QuotaErrorKind::NoData => pb::QuotaErrorKind::NoData,
        q::QuotaErrorKind::RateLimited => pb::QuotaErrorKind::RateLimited,
        q::QuotaErrorKind::Timeout => pb::QuotaErrorKind::Timeout,
        q::QuotaErrorKind::Transport => pb::QuotaErrorKind::Transport,
        q::QuotaErrorKind::InvalidResponse => pb::QuotaErrorKind::InvalidResponse,
    };
    Ok(pb::QuotaError {
        kind: kind.into(),
        detail: error.detail,
        retry_at: error.retry_at.map(timestamp).transpose()?,
        ..Default::default()
    })
}

fn map_meter(meter: q::QuotaMeter) -> Result<pb::QuotaMeter, ()> {
    let applicability = match meter.applicability {
        q::QuotaApplicability::Unspecified => {
            quota_applicability::Kind::Unspecified(Box::default())
        }
        q::QuotaApplicability::AllModels => quota_applicability::Kind::AllModels(Box::default()),
        q::QuotaApplicability::Models(ids) => {
            quota_applicability::Kind::Models(Box::new(pb::QuotaModelIds {
                ids,
                ..Default::default()
            }))
        }
    };
    let measure = match meter.measure {
        q::QuotaMeasure::Unknown => quota_measure::Kind::Unknown(Box::default()),
        q::QuotaMeasure::Unlimited => quota_measure::Kind::Unlimited(Box::default()),
        q::QuotaMeasure::UsedFraction(value) => quota_measure::Kind::UsedFraction(value),
        q::QuotaMeasure::RemainingAmount { value, unit } => {
            quota_measure::Kind::RemainingAmount(Box::new(pb::QuotaRemainingAmount {
                value,
                unit,
                ..Default::default()
            }))
        }
    };
    let severity = meter
        .source_severity
        .map(|severity| pb::QuotaSourceSeverity {
            kind: Some(match severity {
                q::QuotaSourceSeverity::Normal => quota_source_severity::Kind::Known(
                    pb::quota_source_severity::Known::Normal.into(),
                ),
                q::QuotaSourceSeverity::Warning => quota_source_severity::Kind::Known(
                    pb::quota_source_severity::Known::Warning.into(),
                ),
                q::QuotaSourceSeverity::Critical => quota_source_severity::Kind::Known(
                    pb::quota_source_severity::Known::Critical.into(),
                ),
                q::QuotaSourceSeverity::Other(value) => quota_source_severity::Kind::Other(value),
            }),
            ..Default::default()
        });
    Ok(pb::QuotaMeter {
        id: meter.id,
        source_label: meter.source_label,
        source_group_label: meter.source_group_label,
        source_scope_labels: meter.source_scope_labels,
        source_window_label: meter.source_window_label,
        applicability: pb::QuotaApplicability {
            kind: Some(applicability),
            ..Default::default()
        }
        .into(),
        duration: meter.duration.map(duration).into(),
        resets_at: meter.resets_at.map(timestamp).transpose()?,
        measure: pb::QuotaMeasure {
            kind: Some(measure),
            ..Default::default()
        }
        .into(),
        allowed: meter.allowed,
        limit_reached: meter.limit_reached,
        disabled: meter.disabled,
        source_primary: meter.source_primary,
        source_severity: severity.into(),
        ..Default::default()
    })
}

fn duration(value: Duration) -> pb::QuotaDuration {
    pb::QuotaDuration {
        seconds: value.as_secs(),
        nanos: value.subsec_nanos(),
        ..Default::default()
    }
}

/// SystemTime can exceed RFC3339's four-digit year range; never panic or round.
fn timestamp(value: SystemTime) -> Result<String, ()> {
    let (seconds, nanos) = match value.duration_since(UNIX_EPOCH) {
        Ok(value) => (
            i64::try_from(value.as_secs()).map_err(|_| ())?,
            value.subsec_nanos(),
        ),
        Err(error) => {
            let value = error.duration();
            let seconds = i64::try_from(value.as_secs()).map_err(|_| ())?;
            if value.subsec_nanos() == 0 {
                (seconds.checked_neg().ok_or(())?, 0)
            } else {
                (
                    seconds
                        .checked_neg()
                        .and_then(|s| s.checked_sub(1))
                        .ok_or(())?,
                    1_000_000_000 - value.subsec_nanos(),
                )
            }
        }
    };
    let time = DateTime::<Utc>::from_timestamp(seconds, nanos).ok_or(())?;
    if !(0..=9999).contains(&time.year()) {
        return Err(());
    }
    Ok(time.to_rfc3339_opts(SecondsFormat::AutoSi, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::provider::quota_test_support::{
        assert_report_contract, example_snapshot, report_scenarios,
    };
    use buffa::Message;
    use pb::__buffa::oneof::{quota_applicability, quota_measure, quota_source_severity};

    /// What a terminal receives for `expected`, through the wire: every
    /// source fact in protocol fields, nothing rounded or dropped.
    fn projected_exactly(expected: q::QuotaReport) {
        assert_report_contract(&expected);
        let response = response(expected.clone());
        let wire =
            pb::GetProviderQuotaResponse::decode_from_slice(&response.encode_to_vec()).unwrap();
        let report = wire.report.as_option().expect("quota report");
        let (status, error) = match &expected.status {
            q::QuotaStatus::Ready => (pb::QuotaStatus::Ready, None),
            q::QuotaStatus::Unsupported => (pb::QuotaStatus::Unsupported, None),
            q::QuotaStatus::Unavailable(error) => (pb::QuotaStatus::Unavailable, Some(error)),
            q::QuotaStatus::Failed(error) => (pb::QuotaStatus::Failed, Some(error)),
        };
        assert_eq!(report.status.as_known(), Some(status));
        match error {
            None => assert!(report.error.as_option().is_none()),
            Some(error) => {
                let wire = report.error.as_option().expect("an error");
                assert_eq!(wire.kind.as_known(), Some(kind(error.kind)));
                assert_eq!(wire.detail, error.detail);
                assert_eq!(wire.retry_at, error.retry_at.map(|t| timestamp(t).unwrap()));
            }
        }
        let wire_duration = |d: Option<&pb::QuotaDuration>| d.map(|d| (d.seconds, d.nanos));
        let duration = |d: Option<Duration>| d.map(|d| (d.as_secs(), d.subsec_nanos()));
        assert_eq!(
            wire_duration(report.age.as_option()),
            duration(expected.age)
        );
        assert_eq!(
            wire_duration(report.fresh_for.as_option()),
            duration(expected.fresh_for)
        );
        let Some(snapshot) = &expected.snapshot else {
            assert!(report.snapshot.as_option().is_none());
            return;
        };
        let wire = report.snapshot.as_option().expect("a snapshot");
        assert_eq!(wire.observed_at, timestamp(snapshot.observed_at).unwrap());
        assert_eq!(wire.meters.len(), snapshot.meters.len());
        for (wire, meter) in wire.meters.iter().zip(&snapshot.meters) {
            assert_eq!(wire.id, meter.id);
            assert_eq!(wire.source_label, meter.source_label);
            assert_eq!(wire.source_group_label, meter.source_group_label);
            assert_eq!(wire.source_scope_labels, meter.source_scope_labels);
            assert_eq!(wire.source_window_label, meter.source_window_label);
            assert_eq!(
                wire_duration(wire.duration.as_option()),
                duration(meter.duration)
            );
            assert_eq!(
                wire.resets_at,
                meter.resets_at.map(|t| timestamp(t).unwrap())
            );
            assert_eq!(wire.allowed, meter.allowed);
            assert_eq!(wire.limit_reached, meter.limit_reached);
            assert_eq!(wire.disabled, meter.disabled);
            assert_eq!(wire.source_primary, meter.source_primary);
            let applicability = wire.applicability.as_option().and_then(|a| a.kind.as_ref());
            match &meter.applicability {
                q::QuotaApplicability::Unspecified => assert!(matches!(
                    applicability,
                    Some(quota_applicability::Kind::Unspecified(_))
                )),
                q::QuotaApplicability::AllModels => assert!(matches!(
                    applicability,
                    Some(quota_applicability::Kind::AllModels(_))
                )),
                q::QuotaApplicability::Models(ids) => assert!(matches!(
                    applicability,
                    Some(quota_applicability::Kind::Models(models)) if &models.ids == ids
                )),
            }
            let measure = wire.measure.as_option().and_then(|m| m.kind.as_ref());
            match &meter.measure {
                q::QuotaMeasure::Unknown => {
                    assert!(matches!(measure, Some(quota_measure::Kind::Unknown(_))))
                }
                q::QuotaMeasure::Unlimited => {
                    assert!(matches!(measure, Some(quota_measure::Kind::Unlimited(_))))
                }
                q::QuotaMeasure::UsedFraction(value) => assert!(matches!(
                    measure,
                    Some(quota_measure::Kind::UsedFraction(wire)) if wire.to_bits() == value.to_bits()
                )),
                q::QuotaMeasure::RemainingAmount { value, unit } => assert!(matches!(
                    measure,
                    Some(quota_measure::Kind::RemainingAmount(amount))
                        if amount.value == *value && &amount.unit == unit
                )),
            }
            let severity = wire
                .source_severity
                .as_option()
                .and_then(|s| s.kind.as_ref());
            match &meter.source_severity {
                None => assert!(severity.is_none()),
                Some(q::QuotaSourceSeverity::Other(text)) => assert!(matches!(
                    severity,
                    Some(quota_source_severity::Kind::Other(wire)) if wire == text
                )),
                Some(known) => {
                    let expected = match known {
                        q::QuotaSourceSeverity::Normal => pb::quota_source_severity::Known::Normal,
                        q::QuotaSourceSeverity::Warning => {
                            pb::quota_source_severity::Known::Warning
                        }
                        _ => pb::quota_source_severity::Known::Critical,
                    };
                    assert!(matches!(
                        severity,
                        Some(quota_source_severity::Kind::Known(wire))
                            if wire.as_known() == Some(expected)
                    ));
                }
            }
        }
    }

    fn kind(kind: q::QuotaErrorKind) -> pb::QuotaErrorKind {
        match kind {
            q::QuotaErrorKind::AuthenticationRequired => pb::QuotaErrorKind::AuthenticationRequired,
            q::QuotaErrorKind::PermissionDenied => pb::QuotaErrorKind::PermissionDenied,
            q::QuotaErrorKind::NoData => pb::QuotaErrorKind::NoData,
            q::QuotaErrorKind::RateLimited => pb::QuotaErrorKind::RateLimited,
            q::QuotaErrorKind::Timeout => pb::QuotaErrorKind::Timeout,
            q::QuotaErrorKind::Transport => pb::QuotaErrorKind::Transport,
            q::QuotaErrorKind::InvalidResponse => pb::QuotaErrorKind::InvalidResponse,
        }
    }

    #[test]
    fn inverse_mapping_preserves_the_shared_quota_scenarios_exactly() {
        for report in report_scenarios() {
            projected_exactly(report);
        }
    }

    #[test]
    fn inverse_mapping_preserves_independent_source_facts_and_exact_measurements() {
        let applicability = [
            q::QuotaApplicability::Unspecified,
            q::QuotaApplicability::AllModels,
            q::QuotaApplicability::Models(vec!["model-a".into(), "alias-a".into()]),
        ];
        let measures = [
            q::QuotaMeasure::Unknown,
            q::QuotaMeasure::Unlimited,
            q::QuotaMeasure::UsedFraction(0.0),
            q::QuotaMeasure::UsedFraction(1.25),
            q::QuotaMeasure::RemainingAmount {
                value: i64::MIN,
                unit: None,
            },
            q::QuotaMeasure::RemainingAmount {
                value: i64::MAX,
                unit: Some("".into()),
            },
            q::QuotaMeasure::RemainingAmount {
                value: 9_007_199_254_740_993,
                unit: Some("source units".into()),
            },
        ];
        let severity = [
            None,
            Some(q::QuotaSourceSeverity::Normal),
            Some(q::QuotaSourceSeverity::Warning),
            Some(q::QuotaSourceSeverity::Critical),
            Some(q::QuotaSourceSeverity::Other("<source>\u{1b}[31m".into())),
            Some(q::QuotaSourceSeverity::Other("".into())),
        ];
        let mut meters = vec![];
        for allowed in [None, Some(false), Some(true)] {
            for limit_reached in [None, Some(false), Some(true)] {
                for disabled in [None, Some(false), Some(true)] {
                    for source_primary in [None, Some(false), Some(true)] {
                        let index = meters.len();
                        let mut meter = q::QuotaMeter::unknown();
                        meter.id = Some(format!("source-meter-{index}"));
                        meter.source_label = Some("<script>inert</script>\u{1b}[31m&".into());
                        meter.source_group_label = Some("".into());
                        meter.source_scope_labels = vec!["duplicate".into(), "duplicate".into()];
                        meter.source_window_label = Some("source window".into());
                        meter.applicability = applicability[index % applicability.len()].clone();
                        meter.measure = measures[index % measures.len()].clone();
                        meter.source_severity = severity[index % severity.len()].clone();
                        meter.duration = match index % 3 {
                            0 => None,
                            1 => Some(Duration::ZERO),
                            _ => Some(Duration::new(18_001, 987_654_321)),
                        };
                        meter.resets_at = Some(UNIX_EPOCH - Duration::new(1, 123_456_789));
                        meter.allowed = allowed;
                        meter.limit_reached = limit_reached;
                        meter.disabled = disabled;
                        meter.source_primary = source_primary;
                        meters.push(meter);
                    }
                }
            }
        }
        projected_exactly(q::QuotaReport::ready(
            q::QuotaSnapshot {
                observed_at: UNIX_EPOCH + Duration::new(1_800_000_000, 123_456_789),
                meters,
            },
            Duration::new(7, 123),
            Duration::new(53, 987_654_321),
        ));
    }

    #[test]
    fn inverse_mapping_keeps_pre_epoch_timestamps_and_nanoseconds_without_rounding() {
        for (timestamp, text) in [
            (UNIX_EPOCH, "1970-01-01T00:00:00Z"),
            (
                UNIX_EPOCH - Duration::from_nanos(1),
                "1969-12-31T23:59:59.999999999Z",
            ),
            (UNIX_EPOCH - Duration::from_secs(1), "1969-12-31T23:59:59Z"),
            (
                UNIX_EPOCH - Duration::new(1, 1),
                "1969-12-31T23:59:58.999999999Z",
            ),
            (
                UNIX_EPOCH - Duration::new(1_800_000_000, 123_456_789),
                "1912-12-17T15:59:59.876543211Z",
            ),
            (
                UNIX_EPOCH + Duration::new(1, 1),
                "1970-01-01T00:00:01.000000001Z",
            ),
        ] {
            assert_eq!(super::timestamp(timestamp).as_deref(), Ok(text));
            let mut snapshot = example_snapshot();
            snapshot.observed_at = timestamp;
            snapshot.meters[0].resets_at = Some(timestamp);
            projected_exactly(q::QuotaReport::failed(
                q::QuotaError {
                    kind: q::QuotaErrorKind::RateLimited,
                    detail: Some("safe source detail".into()),
                    retry_at: Some(timestamp),
                },
                Some((snapshot, Duration::new(90, 123_456_789))),
            ));
        }
    }

    #[test]
    fn inverse_mapping_preserves_error_detail_retry_and_freshness_presence() {
        for kind in [
            q::QuotaErrorKind::AuthenticationRequired,
            q::QuotaErrorKind::PermissionDenied,
            q::QuotaErrorKind::NoData,
            q::QuotaErrorKind::RateLimited,
            q::QuotaErrorKind::Timeout,
            q::QuotaErrorKind::Transport,
            q::QuotaErrorKind::InvalidResponse,
        ] {
            for detail in [
                None,
                Some("".to_owned()),
                Some("safe source detail".to_owned()),
            ] {
                for retry_at in [None, Some(UNIX_EPOCH - Duration::from_nanos(1))] {
                    let error = q::QuotaError {
                        kind,
                        detail: detail.clone(),
                        retry_at,
                    };
                    projected_exactly(q::QuotaReport::unavailable(error.clone()));
                    projected_exactly(q::QuotaReport::failed(error.clone(), None));
                    if !matches!(
                        kind,
                        q::QuotaErrorKind::AuthenticationRequired
                            | q::QuotaErrorKind::PermissionDenied
                    ) {
                        projected_exactly(q::QuotaReport::failed(
                            error,
                            Some((
                                q::QuotaSnapshot {
                                    observed_at: UNIX_EPOCH,
                                    meters: vec![],
                                },
                                Duration::ZERO,
                            )),
                        ));
                    }
                }
            }
        }
        // Presence of an empty snapshot and zero freshness is not no observation.
        projected_exactly(q::QuotaReport::ready(
            q::QuotaSnapshot {
                observed_at: UNIX_EPOCH,
                meters: vec![],
            },
            Duration::ZERO,
            Duration::ZERO,
        ));
        projected_exactly(q::QuotaReport::unsupported());
    }
}
