//! Separate diagnostic evidence from errors sent to a model. Reports are
//! opt-in human presentation; a tagged error's model view fails closed to its
//! producer-supplied summary, never an arbitrary formatted cause chain.

use std::fmt;

/// Non-model evidence attached without erasing the original typed failure.
/// Providers must supply a summary that does not reflect their raw response.
pub struct ErrorDiagnostics {
    model_summary: String,
    report: String,
}

impl fmt::Display for ErrorDiagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.model_summary)
    }
}

impl fmt::Debug for ErrorDiagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ErrorDiagnostics")
            .field("model_summary", &self.model_summary)
            .field("report", &"<diagnostics only>")
            .finish()
    }
}

impl std::error::Error for ErrorDiagnostics {}

/// Attach a report as typed context. Display/Debug of this context is summary
/// only; the cause remains downcastable for retry, authentication and accounting.
pub fn attach(
    error: anyhow::Error,
    model_summary: impl Into<String>,
    report: impl Into<String>,
) -> anyhow::Error {
    error.context(ErrorDiagnostics {
        model_summary: model_summary.into(),
        report: report.into(),
    })
}

/// Use before flattening an error into a reply, tool result or model feedback.
/// Even an outer context may contain private reflected data, so tagged failures
/// return only the trusted summary. Untagged errors retain their usual detail.
pub fn model_error(error: &anyhow::Error) -> String {
    match error.downcast_ref::<ErrorDiagnostics>() {
        Some(diagnostics) => diagnostics.model_summary.clone(),
        None => format!("{error:#}"),
    }
}

/// Full diagnostic view for human event streams, panels and private records.
/// Never use this to construct a model-facing Item or tool result.
pub fn diagnostic_error(error: &anyhow::Error) -> String {
    match error.downcast_ref::<ErrorDiagnostics>() {
        Some(diagnostics) => format!("{error:#}\n\n{}", diagnostics.report),
        None => format!("{error:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ResponseFailure;

    const SECRET: &str = "PRIVATE_RESPONSE_DUMP_SENTINEL";

    #[test]
    fn reports_are_opt_in_and_original_failure_types_survive() {
        let failure = ResponseFailure::new(
            "measured failure",
            crate::Usage {
                input: 17,
                output: 3,
                ..Default::default()
            },
            None,
        );
        let error = attach(
            failure.into(),
            "provider response could not be used",
            SECRET,
        );
        assert_eq!(model_error(&error), "provider response could not be used");
        assert!(!error.to_string().contains(SECRET));
        assert!(!format!("{error:#}").contains(SECRET));
        assert!(!format!("{error:?}").contains(SECRET));
        assert!(diagnostic_error(&error).contains(SECRET));
        assert_eq!(
            error
                .downcast_ref::<ResponseFailure>()
                .unwrap()
                .usage()
                .input,
            17
        );
        assert!(
            !format!("{:?}", error.downcast_ref::<ErrorDiagnostics>().unwrap()).contains(SECRET)
        );
    }

    #[test]
    fn model_view_does_not_trust_private_outer_contexts_or_original_cause_strings() {
        let error = attach(
            anyhow::anyhow!("original opaque response: {SECRET}"),
            "provider connection closed",
            format!("captured response: {SECRET}"),
        )
        .context(format!("outer private context: {SECRET}"));
        assert_eq!(model_error(&error), "provider connection closed");
        let human = diagnostic_error(&error);
        assert!(human.contains("outer private context"));
        assert!(human.contains("original opaque response"));
        assert!(human.contains("captured response"));
    }

    #[test]
    fn untagged_errors_keep_the_existing_chain_in_both_views() {
        let error = anyhow::anyhow!("inner failure").context("operation failed");
        assert_eq!(model_error(&error), "operation failed: inner failure");
        assert_eq!(diagnostic_error(&error), model_error(&error));
    }
}
