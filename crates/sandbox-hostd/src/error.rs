//! Typed failures. Engine code returns `anyhow::Error`; a [`Fault`] anywhere in
//! its chain carries the Connect code the caller sees: those host.proto's
//! header lists, plus `permission_denied` (the proxy's Hold and Release).
//! Anything without one is `internal`.

use connectrpc::{ConnectError, ErrorCode};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    NotFound,
    AlreadyExists,
    /// Wrong state, or fenced.
    FailedPrecondition,
    /// Revision mismatch, or a request ID reused with another intent.
    Aborted,
    /// Busy: active calls, or the guest has not drained.
    Unavailable,
    /// Limits, pool space.
    ResourceExhausted,
    InvalidArgument,
    Unimplemented,
    PermissionDenied,
    Internal,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        self.connect().as_str()
    }

    pub fn connect(self) -> ErrorCode {
        match self {
            Code::NotFound => ErrorCode::NotFound,
            Code::AlreadyExists => ErrorCode::AlreadyExists,
            Code::FailedPrecondition => ErrorCode::FailedPrecondition,
            Code::Aborted => ErrorCode::Aborted,
            Code::Unavailable => ErrorCode::Unavailable,
            Code::ResourceExhausted => ErrorCode::ResourceExhausted,
            Code::InvalidArgument => ErrorCode::InvalidArgument,
            Code::Unimplemented => ErrorCode::Unimplemented,
            Code::PermissionDenied => ErrorCode::PermissionDenied,
            Code::Internal => ErrorCode::Internal,
        }
    }
}

/// A failure with a definite Connect code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub code: Code,
    pub message: String,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Fault {}

pub fn fault(code: Code, message: impl Into<String>) -> anyhow::Error {
    Fault {
        code,
        message: message.into(),
    }
    .into()
}

/// `ensure!` with a code.
macro_rules! require {
    ($condition:expr, $code:ident, $($message:tt)+) => {
        if !$condition {
            return Err($crate::error::fault($crate::error::Code::$code, format!($($message)+)));
        }
    };
}
/// `bail!` with a code.
macro_rules! refuse {
    ($code:ident, $($message:tt)+) => {
        return Err($crate::error::fault($crate::error::Code::$code, format!($($message)+)))
    };
}
pub(crate) use {refuse, require};

/// The code of the outermost [`Fault`], else `internal`.
pub fn code_of(error: &anyhow::Error) -> Code {
    fault_of(error).map_or(Code::Internal, |fault| fault.code)
}

/// A Fault attached with `.context(..)` is an anyhow context, which `chain()`
/// never yields (it yields the context's message, then the wrapped error), so
/// contexts are searched first, by downcasting: they lie outside the error
/// they wrap. `.context(fault(..))` attaches an `anyhow::Error`.
fn fault_of(error: &anyhow::Error) -> Option<&Fault> {
    error
        .downcast_ref::<anyhow::Error>()
        .and_then(fault_of)
        .or_else(|| error.downcast_ref::<Fault>())
        .or_else(|| {
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<Fault>())
        })
}

pub fn to_connect(error: &anyhow::Error) -> ConnectError {
    let message = redact(&format!("{error:#}"));
    if code_of(error) == Code::Internal {
        // The host's journal keeps the unredacted chain for the operator.
        eprintln!("internal error returned to a client: {error:#}");
    }
    ConnectError::new(code_of(error).connect(), message)
}

/// The host's data directory, named in client messages only as `<data_dir>`.
static DATA_DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Set once at startup.
pub fn set_data_dir(path: &std::path::Path) {
    let _ = DATA_DIR.set(path.to_string_lossy().trim_end_matches('/').to_owned());
}

/// The data directory of every test in this binary: `set_data_dir` takes
/// effect once per process, so tests must agree on it.
#[cfg(test)]
pub fn test_data_dir() -> &'static str {
    const DIR: &str = "/var/lib/bruh-sandbox";
    // A trailing slash is not part of the name.
    set_data_dir(std::path::Path::new("/var/lib/bruh-sandbox/"));
    assert_eq!(DATA_DIR.get().map(String::as_str), Some(DIR));
    DIR
}

/// Clients never receive host paths below the data directory.
pub fn redact(message: &str) -> String {
    match DATA_DIR.get() {
        Some(dir) if !dir.is_empty() => message.replace(dir.as_str(), "<data_dir>"),
        _ => message.to_owned(),
    }
}

/// A recorded failure, replayed with its original code.
pub fn recorded(code: Option<&str>, message: Option<&str>) -> ConnectError {
    let code = code
        .and_then(|code| code.parse::<ErrorCode>().ok())
        .unwrap_or(ErrorCode::Internal);
    ConnectError::new(code, message.unwrap_or("operation failed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    fn busy() -> anyhow::Result<()> {
        require!(1 + 1 == 3, Unavailable, "sandbox {} is busy", "x");
        Ok(())
    }

    #[test]
    fn codes_survive_context_and_default_to_internal() {
        let error = busy().context("pause").unwrap_err();
        assert_eq!(code_of(&error), Code::Unavailable);
        let connect = to_connect(&error);
        assert_eq!(connect.code, ErrorCode::Unavailable);
        assert!(
            connect
                .message
                .as_deref()
                .unwrap()
                .contains("sandbox x is busy")
        );
        assert_eq!(code_of(&anyhow::anyhow!("disk on fire")), Code::Internal);
    }

    /// A code attached as context, as host.rs does for image resolution
    /// (F41): `chain()` alone never reaches it.
    #[test]
    fn codes_attached_as_context_are_found_and_the_outermost_wins() {
        let resolve = anyhow::anyhow!("manifest unknown")
            .context(fault(Code::InvalidArgument, "resolve image x"));
        assert_eq!(code_of(&resolve), Code::InvalidArgument);
        let wrapped = anyhow::anyhow!("manifest unknown")
            .context(fault(Code::InvalidArgument, "resolve image x"))
            .context("reserve");
        assert_eq!(code_of(&wrapped), Code::InvalidArgument);
        assert_eq!(to_connect(&wrapped).code, ErrorCode::InvalidArgument);
        let typed = anyhow::anyhow!("inner").context(Fault {
            code: Code::NotFound,
            message: "gone".into(),
        });
        assert_eq!(code_of(&typed), Code::NotFound);
        let outer =
            fault(Code::Unavailable, "busy").context(fault(Code::FailedPrecondition, "start"));
        assert_eq!(code_of(&outer), Code::FailedPrecondition);
        let plain = anyhow::anyhow!("inner").context(anyhow::anyhow!("no code"));
        assert_eq!(code_of(&plain), Code::Internal);
    }

    #[test]
    fn client_messages_never_name_the_data_directory() {
        let dir = test_data_dir();
        let error = anyhow::anyhow!("{dir}/working/x has no bundle/rootfs")
            .context(fault(Code::FailedPrecondition, "start"));
        let connect = to_connect(&error);
        assert_eq!(connect.code, ErrorCode::FailedPrecondition);
        let message = connect.message.unwrap();
        assert!(!message.contains(dir), "{message}");
        assert!(message.contains("<data_dir>/working/x"), "{message}");
    }

    #[test]
    fn every_code_round_trips_through_its_recorded_name() {
        for code in [
            Code::NotFound,
            Code::AlreadyExists,
            Code::FailedPrecondition,
            Code::Aborted,
            Code::Unavailable,
            Code::ResourceExhausted,
            Code::InvalidArgument,
            Code::Unimplemented,
            Code::PermissionDenied,
            Code::Internal,
        ] {
            let replayed = recorded(Some(code.as_str()), Some("m"));
            assert_eq!(replayed.code, code.connect());
        }
        assert_eq!(recorded(Some("bogus"), None).code, ErrorCode::Internal);
    }
}
