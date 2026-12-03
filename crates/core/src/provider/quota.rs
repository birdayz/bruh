//! Data-only subscription quota observations. No inference policy or rendering.
//!
//! Providers normalize one authoritative passive source and validate its entire
//! projection before publishing it. Labels are inert source data, never identity,
//! model matching, grouping instructions, or render-ready text.

use std::time::{Duration, SystemTime};

mod cache;
pub use cache::{QuotaAuth, QuotaCache, QuotaClock, QuotaFetch};

/// Shared projection bounds. Adapters may impose stricter source limits.
pub const MAX_METERS: usize = 256;
pub const MAX_TEXT_BYTES: usize = 4096;
pub const MAX_MODEL_IDS: usize = 256;
pub const MAX_SCOPE_LABELS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaRefresh {
    IfStale,
    /// Bypass freshness, not singleflight, attempt spacing, or backoff.
    Refresh,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaReport {
    pub snapshot: Option<QuotaSnapshot>,
    pub status: QuotaStatus,
    /// Provider-computed monotonic time since successful local receipt.
    pub age: Option<Duration>,
    /// Remaining local freshness, capped by TTL and reset; zero means stale.
    pub fresh_for: Option<Duration>,
}

impl QuotaReport {
    pub fn unsupported() -> Self {
        Self {
            snapshot: None,
            status: QuotaStatus::Unsupported,
            age: None,
            fresh_for: None,
        }
    }

    pub fn ready(snapshot: QuotaSnapshot, age: Duration, fresh_for: Duration) -> Self {
        Self {
            snapshot: Some(snapshot),
            status: QuotaStatus::Ready,
            age: Some(age),
            fresh_for: Some(fresh_for),
        }
    }

    pub fn unavailable(error: QuotaError) -> Self {
        Self {
            snapshot: None,
            status: QuotaStatus::Unavailable(error),
            age: None,
            fresh_for: None,
        }
    }

    pub fn failed(error: QuotaError, retained: Option<(QuotaSnapshot, Duration)>) -> Self {
        let (snapshot, age, fresh_for) = match retained {
            Some((snapshot, age)) => (Some(snapshot), Some(age), Some(Duration::ZERO)),
            None => (None, None, None),
        };
        Self {
            snapshot,
            status: QuotaStatus::Failed(error),
            age,
            fresh_for,
        }
    }

    /// Validate structural/size invariants, never infer permission or UI policy.
    /// Providers remain responsible for evidence, privacy, and source semantics.
    pub fn validate(&self) -> Result<(), QuotaValidationError> {
        let present = self.snapshot.is_some();
        if present != self.age.is_some() || present != self.fresh_for.is_some() {
            return Err(QuotaValidationError::SnapshotTiming);
        }
        match &self.status {
            QuotaStatus::Ready if !present => return Err(QuotaValidationError::StatusSnapshot),
            QuotaStatus::Unsupported | QuotaStatus::Unavailable(_) if present => {
                return Err(QuotaValidationError::StatusSnapshot);
            }
            QuotaStatus::Failed(_) if present && self.fresh_for != Some(Duration::ZERO) => {
                return Err(QuotaValidationError::FailedFreshness);
            }
            _ => {}
        }
        if let QuotaStatus::Unavailable(error) | QuotaStatus::Failed(error) = &self.status {
            error.validate()?;
            if present
                && matches!(
                    error.kind,
                    QuotaErrorKind::AuthenticationRequired | QuotaErrorKind::PermissionDenied
                )
            {
                return Err(QuotaValidationError::AuthenticationSnapshot);
            }
        }
        if let Some(snapshot) = &self.snapshot {
            snapshot.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaStatus {
    Ready,
    Unsupported,
    Unavailable(QuotaError),
    Failed(QuotaError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaError {
    pub kind: QuotaErrorKind,
    /// Safe diagnostic data, not final UI wording or raw source errors.
    pub detail: Option<String>,
    pub retry_at: Option<SystemTime>,
}

impl QuotaError {
    pub fn new(kind: QuotaErrorKind) -> Self {
        Self {
            kind,
            detail: None,
            retry_at: None,
        }
    }

    pub fn validate(&self) -> Result<(), QuotaValidationError> {
        text(&self.detail)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaErrorKind {
    AuthenticationRequired,
    PermissionDenied,
    NoData,
    RateLimited,
    Timeout,
    Transport,
    InvalidResponse,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaSnapshot {
    /// Original local successful receipt, not the source's wall clock.
    pub observed_at: SystemTime,
    pub meters: Vec<QuotaMeter>,
}

impl QuotaSnapshot {
    pub fn validate(&self) -> Result<(), QuotaValidationError> {
        if self.meters.len() > MAX_METERS {
            return Err(QuotaValidationError::TooManyMeters);
        }
        for meter in &self.meters {
            meter.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaMeter {
    /// Established non-secret source/adapter identity, never a hashed label.
    pub id: Option<String>,
    pub source_label: Option<String>,
    pub source_group_label: Option<String>,
    pub source_scope_labels: Vec<String>,
    pub applicability: QuotaApplicability,
    pub source_window_label: Option<String>,
    pub duration: Option<Duration>,
    pub resets_at: Option<SystemTime>,
    pub measure: QuotaMeasure,
    pub allowed: Option<bool>,
    pub limit_reached: Option<bool>,
    /// Disabled source bucket, not an unavailable model or unlimited meter.
    pub disabled: Option<bool>,
    pub source_primary: Option<bool>,
    pub source_severity: Option<QuotaSourceSeverity>,
}

impl QuotaMeter {
    /// A status-only or incompletely measured row; all source facts absent.
    pub fn unknown() -> Self {
        Self {
            id: None,
            source_label: None,
            source_group_label: None,
            source_scope_labels: Vec::new(),
            applicability: QuotaApplicability::Unspecified,
            source_window_label: None,
            duration: None,
            resets_at: None,
            measure: QuotaMeasure::Unknown,
            allowed: None,
            limit_reached: None,
            disabled: None,
            source_primary: None,
            source_severity: None,
        }
    }

    pub fn validate(&self) -> Result<(), QuotaValidationError> {
        for value in [
            &self.id,
            &self.source_label,
            &self.source_group_label,
            &self.source_window_label,
        ] {
            text(value)?;
        }
        if self.source_scope_labels.len() > MAX_SCOPE_LABELS {
            return Err(QuotaValidationError::TooManyScopeLabels);
        }
        if self
            .source_scope_labels
            .iter()
            .any(|label| label.len() > MAX_TEXT_BYTES)
        {
            return Err(QuotaValidationError::TextTooLong);
        }
        if self.id.as_ref().is_some_and(String::is_empty) {
            return Err(QuotaValidationError::EmptyIdentity);
        }
        if let QuotaApplicability::Models(ids) = &self.applicability {
            if ids.is_empty() || ids.len() > MAX_MODEL_IDS {
                return Err(QuotaValidationError::ModelIds);
            }
            for id in ids {
                if id.is_empty() || id.len() > MAX_TEXT_BYTES {
                    return Err(QuotaValidationError::ModelIds);
                }
            }
        }
        if let QuotaMeasure::UsedFraction(value) = self.measure
            && (!value.is_finite() || value < 0.0)
        {
            return Err(QuotaValidationError::InvalidFraction);
        }
        if let QuotaMeasure::RemainingAmount { unit, .. } = &self.measure {
            text(unit)?;
        }
        if let Some(QuotaSourceSeverity::Other(value)) = &self.source_severity
            && value.len() > MAX_TEXT_BYTES
        {
            return Err(QuotaValidationError::TextTooLong);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaApplicability {
    Unspecified,
    AllModels,
    /// Positive evidence only; unmatched models are not proven inapplicable.
    Models(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum QuotaMeasure {
    Unknown,
    /// Finite, nonnegative used fraction. Overage above 1 requires source evidence.
    UsedFraction(f64),
    /// Exact source integer; negative/sentinel semantics require source evidence.
    RemainingAmount {
        value: i64,
        unit: Option<String>,
    },
    /// Explicit source evidence, never inferred from missing data.
    Unlimited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaSourceSeverity {
    Normal,
    Warning,
    Critical,
    Other(String),
}

/// Neutral structural failures; never includes untrusted source strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaValidationError {
    SnapshotTiming,
    StatusSnapshot,
    FailedFreshness,
    AuthenticationSnapshot,
    TooManyMeters,
    TextTooLong,
    TooManyScopeLabels,
    EmptyIdentity,
    ModelIds,
    InvalidFraction,
}

impl std::fmt::Display for QuotaValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid quota projection: {self:?}")
    }
}
impl std::error::Error for QuotaValidationError {}

fn text(value: &Option<String>) -> Result<(), QuotaValidationError> {
    if value
        .as_ref()
        .is_some_and(|value| value.len() > MAX_TEXT_BYTES)
    {
        Err(QuotaValidationError::TextTooLong)
    } else {
        Ok(())
    }
}
