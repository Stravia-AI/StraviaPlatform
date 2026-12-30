use std::time::Duration;

use stravia_runtime_contract::protocol::ir::AiErrorKind;
use stravia_vendor_sdk::ErrorKind;

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("plugin is not a valid WebAssembly Component")]
    InvalidComponent(String),
    #[error("plugin imports forbidden interface `{0}`")]
    ForbiddenImport(String),
    /// Actual import or required-export types cannot be linked by this host.
    #[error("plugin component contract is incompatible with this host")]
    IncompatibleComponent(String),
    #[error(
        "plugin interface `{interface}` requires ABI {required}, but this host supports {available}; rebuild the plugin for this host"
    )]
    IncompatibleAbi {
        interface: String,
        required: String,
        available: &'static str,
    },
    #[error(
        "plugin interface `{interface}` requires ABI {required}, but this host supports {available}"
    )]
    RequiresNewerHost {
        interface: String,
        required: String,
        available: &'static str,
    },
    #[error("plugin descriptor could not be read")]
    DescriptorExecution(String),
    #[error("plugin descriptor is not valid JSON")]
    DescriptorJson(#[source] serde_json::Error),
    #[error("plugin descriptor is invalid: {0}")]
    DescriptorInvalid(String),
    #[error("plugin canonical format {actual} is not supported (expected {expected})")]
    CanonicalFormat { actual: u32, expected: u32 },
    #[error("persistent compilation cache is unavailable: {0}")]
    CompilationCache(String),
}

/// Execution failures format only host-owned summaries. Guest-provided error
/// messages and trap text are never used as `safe_summary`. Product-owned error
/// projections may expose upstream diagnostics only after credential redaction.
#[derive(Clone, thiserror::Error)]
pub enum RuntimeError {
    #[error("{safe_summary}")]
    Plugin {
        kind: ErrorKind,
        safe_summary: &'static str,
        diagnostic_message: String,
        upstream_status: Option<u16>,
    },
    #[error("vendor operation was cancelled")]
    Cancelled,
    #[error("vendor operation exceeded its deadline")]
    DeadlineExceeded,
    #[error("vendor plugin exceeded a resource limit")]
    ResourceExhausted,
    #[error("vendor plugin execution failed")]
    Trapped,
    #[error("vendor plugin returned an invalid typed result")]
    InvalidOutput,
}

impl std::fmt::Debug for RuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("RuntimeError")
            .field(&format_args!("{self}"))
            .finish()
    }
}

impl RuntimeError {
    pub fn from_guest(
        kind: ErrorKind,
        diagnostic_message: String,
        upstream_status: Option<u16>,
    ) -> Self {
        let safe_summary = match &kind {
            ErrorKind::Unsupported => "vendor operation is not supported",
            ErrorKind::Invalid => "vendor operation input was rejected",
            ErrorKind::InvalidResponse => "vendor upstream response could not be parsed",
            ErrorKind::Auth => "vendor authentication failed",
            ErrorKind::ContinuationNotFound => "vendor continuation is no longer available",
            ErrorKind::ContinuationUnavailable => "vendor continuation socket is unavailable",
            ErrorKind::ProtectedReasoningRejected => "vendor rejected protected reasoning replay",
            ErrorKind::Upstream(_) if kind.account_hold_signal().is_some() => {
                "vendor account requires manual intervention"
            }
            ErrorKind::Upstream(_) if kind.is_vendor_invalid_request() => {
                "vendor rejected request as invalid"
            }
            ErrorKind::Upstream(_) if kind.is_protocol_violation() => {
                "vendor upstream response violated the protocol"
            }
            ErrorKind::Upstream(_) => "vendor upstream request failed",
            ErrorKind::Trapped => "vendor plugin execution failed",
            ErrorKind::Cancelled => "vendor operation was cancelled",
            ErrorKind::DeadlineExceeded => "vendor operation exceeded its deadline",
            ErrorKind::ResourceExhausted => "vendor plugin exceeded a resource limit",
            ErrorKind::ProviderNotFound => "vendor provider profile is no longer available",
        };
        Self::Plugin {
            kind,
            safe_summary,
            diagnostic_message,
            upstream_status,
        }
    }

    /// Canonical model classification supplied by an upstream failure. Local
    /// lifecycle and validation failures always return `None`.
    pub fn model_error_kind(&self) -> Option<AiErrorKind> {
        match self {
            Self::Plugin { kind, .. } => kind.model_error_kind(),
            _ => None,
        }
    }

    /// Retry-After observed by the guest. This is policy input only; neither
    /// the SDK nor runtime sleeps or retries on its own.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Plugin { kind, .. } => kind.retry_after(),
            _ => None,
        }
    }

    pub fn upstream_status(&self) -> Option<u16> {
        match self {
            Self::Plugin {
                upstream_status, ..
            } => *upstream_status,
            _ => None,
        }
    }

    /// Untrusted guest text retained only for redacted diagnostics.
    pub fn diagnostic_message(&self) -> Option<&str> {
        match self {
            Self::Plugin {
                diagnostic_message, ..
            } => Some(diagnostic_message),
            _ => None,
        }
    }

    pub fn transport_failure(&self) -> Option<stravia_vendor_sdk::TransportFailure> {
        match self {
            Self::Plugin { kind, .. } => kind.transport_failure(),
            _ => None,
        }
    }

    pub fn is_upstream_failure(&self) -> bool {
        matches!(self, Self::Plugin { kind, .. } if kind.is_upstream_failure())
    }

    pub fn account_hold_signal(&self) -> Option<stravia_vendor_sdk::AccountHoldSignal> {
        match self {
            Self::Plugin { kind, .. } => kind.account_hold_signal(),
            _ => None,
        }
    }

    pub fn is_vendor_invalid_request(&self) -> bool {
        match self {
            Self::Plugin { kind, .. } => kind.is_vendor_invalid_request(),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_diagnostics_are_not_exposed_by_error_formatting() {
        let secret = "untrusted-upstream-credential";
        let error = RuntimeError::from_guest(
            ErrorKind::upstream_unknown(),
            format!("invalid token: {secret}"),
            Some(403),
        );
        assert!(!error.to_string().contains(secret));
        assert!(!format!("{error:?}").contains(secret));
    }

    #[test]
    fn exposes_only_typed_upstream_retry_facts() {
        let error = RuntimeError::from_guest(
            ErrorKind::upstream_transport(
                Some(AiErrorKind::RateLimitError),
                Some(Duration::from_secs(11)),
                stravia_vendor_sdk::TransportFailure::Websocket,
            ),
            "rate limited".into(),
            Some(429),
        );
        assert!(error.is_upstream_failure());
        assert_eq!(error.model_error_kind(), Some(AiErrorKind::RateLimitError));
        assert_eq!(error.retry_after(), Some(Duration::from_secs(11)));
        assert_eq!(error.upstream_status(), Some(429));
        assert!(matches!(
            error.transport_failure(),
            Some(stravia_vendor_sdk::TransportFailure::Websocket)
        ));

        let trapped = RuntimeError::from_guest(
            ErrorKind::Trapped,
            "untrusted trap detail".into(),
            Some(503),
        );
        assert!(!trapped.is_upstream_failure());
        assert_eq!(trapped.model_error_kind(), None);
        assert_eq!(trapped.retry_after(), None);
    }
}
