use std::fmt;

use serde::{Deserialize, Serialize};

use crate::constants::{EXIT_CODE_CREDENTIAL_REVOKED, EXIT_CODE_PROTOCOL_INCOMPATIBLE};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskErrorCategory {
    CapacityOrState,
    ExecutionFailure,
    CallerInvalidInput,
    AuthorizationOrCancelled,
}

impl TaskErrorCategory {
    pub const fn allows_fast_failover(self) -> bool {
        matches!(self, Self::CapacityOrState)
    }

    pub const fn counts_toward_cooldown(self) -> bool {
        matches!(self, Self::ExecutionFailure)
    }

    pub const fn is_retryable_by_routing(self) -> bool {
        matches!(self, Self::CapacityOrState | Self::ExecutionFailure)
    }

    pub const fn is_client_error(self) -> bool {
        matches!(self, Self::CallerInvalidInput)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskErrorCode {
    // Capacity / state rejection
    SlotBusy,
    QueueTimeout,
    WorkerDraining,
    ModelUnavailable,
    // Execution failure
    EngineCrashed,
    Oom,
    ExecutionFailed,
    TransferFailed,
    InternalError,
    // Caller invalid input
    InvalidInput,
    UnsupportedParameter,
    PayloadTooLarge,
    ContentRejected,
    // Authorization / cancellation
    EntitlementDenied,
    CapabilityDisabled,
    Cancelled,
    // Forward compatibility
    #[serde(other)]
    Unknown,
}

impl TaskErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SlotBusy => "slot_busy",
            Self::QueueTimeout => "queue_timeout",
            Self::WorkerDraining => "worker_draining",
            Self::ModelUnavailable => "model_unavailable",
            Self::EngineCrashed => "engine_crashed",
            Self::Oom => "oom",
            Self::ExecutionFailed => "execution_failed",
            Self::TransferFailed => "transfer_failed",
            Self::InternalError => "internal_error",
            Self::InvalidInput => "invalid_input",
            Self::UnsupportedParameter => "unsupported_parameter",
            Self::PayloadTooLarge => "payload_too_large",
            Self::ContentRejected => "content_rejected",
            Self::EntitlementDenied => "entitlement_denied",
            Self::CapabilityDisabled => "capability_disabled",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    pub const fn category(self) -> TaskErrorCategory {
        match self {
            Self::SlotBusy | Self::QueueTimeout | Self::WorkerDraining | Self::ModelUnavailable => {
                TaskErrorCategory::CapacityOrState
            }
            Self::EngineCrashed
            | Self::Oom
            | Self::ExecutionFailed
            | Self::TransferFailed
            | Self::InternalError
            | Self::Unknown => TaskErrorCategory::ExecutionFailure,
            Self::InvalidInput
            | Self::UnsupportedParameter
            | Self::PayloadTooLarge
            | Self::ContentRejected => TaskErrorCategory::CallerInvalidInput,
            Self::EntitlementDenied | Self::CapabilityDisabled | Self::Cancelled => {
                TaskErrorCategory::AuthorizationOrCancelled
            }
        }
    }

    pub const fn allows_fast_failover(self) -> bool {
        self.category().allows_fast_failover()
    }

    pub const fn counts_toward_cooldown(self) -> bool {
        self.category().counts_toward_cooldown()
    }

    pub const fn is_retryable_by_routing(self) -> bool {
        self.category().is_retryable_by_routing()
    }

    pub const fn is_client_error(self) -> bool {
        self.category().is_client_error()
    }
}

impl fmt::Display for TaskErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskError {
    pub code: TaskErrorCode,
    /// Optional category sent on the wire so older peers can classify unknown future codes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<TaskErrorCategory>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl TaskError {
    pub fn new(code: TaskErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            category: Some(code.category()),
            message: message.into(),
            details: None,
            retry_after_ms: None,
        }
    }

    pub fn effective_category(&self) -> TaskErrorCategory {
        match self.code {
            TaskErrorCode::Unknown => self.category.unwrap_or(TaskErrorCategory::ExecutionFailure),
            known => known.category(),
        }
    }

    pub fn allows_fast_failover(&self) -> bool {
        self.effective_category().allows_fast_failover()
    }

    pub fn counts_toward_cooldown(&self) -> bool {
        self.effective_category().counts_toward_cooldown()
    }

    pub fn is_retryable_by_routing(&self) -> bool {
        self.effective_category().is_retryable_by_routing()
    }

    pub fn is_client_error(&self) -> bool {
        self.effective_category().is_client_error()
    }
}

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for TaskError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelloRejectCode {
    ProtocolVersionMismatch,
    WorkerDisabled,
    WorkerRevoked,
    WorkerQuotaExceeded,
    EntitlementConflict,
    InvalidHello,
    ServerBusy,
    #[serde(other)]
    Unknown,
}

impl HelloRejectCode {
    pub const fn suggested_exit_code(self) -> Option<i32> {
        match self {
            Self::ProtocolVersionMismatch => Some(EXIT_CODE_PROTOCOL_INCOMPATIBLE),
            Self::WorkerRevoked => Some(EXIT_CODE_CREDENTIAL_REVOKED),
            Self::WorkerDisabled
            | Self::WorkerQuotaExceeded
            | Self::EntitlementConflict
            | Self::InvalidHello
            | Self::ServerBusy
            | Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskCancelReason {
    CallerDisconnected,
    ExecutionTimeout,
    AdminForceCancel,
    ReconnectGraceExpired,
    PlatformRestarted,
    EntitlementDowngraded,
    WorkerShuttingDown,
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_error_category_policies_and_json_roundtrip() {
        let cases = [
            (
                TaskErrorCategory::CapacityOrState,
                r#""capacity_or_state""#,
                true,
                false,
                true,
                false,
            ),
            (
                TaskErrorCategory::ExecutionFailure,
                r#""execution_failure""#,
                false,
                true,
                true,
                false,
            ),
            (
                TaskErrorCategory::CallerInvalidInput,
                r#""caller_invalid_input""#,
                false,
                false,
                false,
                true,
            ),
            (
                TaskErrorCategory::AuthorizationOrCancelled,
                r#""authorization_or_cancelled""#,
                false,
                false,
                false,
                false,
            ),
        ];

        for (cat, json, failover, cooldown, retryable, client) in cases {
            assert_eq!(serde_json::to_string(&cat).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<TaskErrorCategory>(json).unwrap(),
                cat
            );
            assert_eq!(cat.allows_fast_failover(), failover);
            assert_eq!(cat.counts_toward_cooldown(), cooldown);
            assert_eq!(cat.is_retryable_by_routing(), retryable);
            assert_eq!(cat.is_client_error(), client);
        }
    }

    #[test]
    fn task_error_code_classification_json_roundtrip_and_forward_compat() {
        let cases = [
            (
                TaskErrorCode::SlotBusy,
                "slot_busy",
                TaskErrorCategory::CapacityOrState,
            ),
            (
                TaskErrorCode::QueueTimeout,
                "queue_timeout",
                TaskErrorCategory::CapacityOrState,
            ),
            (
                TaskErrorCode::WorkerDraining,
                "worker_draining",
                TaskErrorCategory::CapacityOrState,
            ),
            (
                TaskErrorCode::ModelUnavailable,
                "model_unavailable",
                TaskErrorCategory::CapacityOrState,
            ),
            (
                TaskErrorCode::EngineCrashed,
                "engine_crashed",
                TaskErrorCategory::ExecutionFailure,
            ),
            (
                TaskErrorCode::Oom,
                "oom",
                TaskErrorCategory::ExecutionFailure,
            ),
            (
                TaskErrorCode::ExecutionFailed,
                "execution_failed",
                TaskErrorCategory::ExecutionFailure,
            ),
            (
                TaskErrorCode::TransferFailed,
                "transfer_failed",
                TaskErrorCategory::ExecutionFailure,
            ),
            (
                TaskErrorCode::InternalError,
                "internal_error",
                TaskErrorCategory::ExecutionFailure,
            ),
            (
                TaskErrorCode::InvalidInput,
                "invalid_input",
                TaskErrorCategory::CallerInvalidInput,
            ),
            (
                TaskErrorCode::UnsupportedParameter,
                "unsupported_parameter",
                TaskErrorCategory::CallerInvalidInput,
            ),
            (
                TaskErrorCode::PayloadTooLarge,
                "payload_too_large",
                TaskErrorCategory::CallerInvalidInput,
            ),
            (
                TaskErrorCode::ContentRejected,
                "content_rejected",
                TaskErrorCategory::CallerInvalidInput,
            ),
            (
                TaskErrorCode::EntitlementDenied,
                "entitlement_denied",
                TaskErrorCategory::AuthorizationOrCancelled,
            ),
            (
                TaskErrorCode::CapabilityDisabled,
                "capability_disabled",
                TaskErrorCategory::AuthorizationOrCancelled,
            ),
            (
                TaskErrorCode::Cancelled,
                "cancelled",
                TaskErrorCategory::AuthorizationOrCancelled,
            ),
            (
                TaskErrorCode::Unknown,
                "unknown",
                TaskErrorCategory::ExecutionFailure,
            ),
        ];

        for (code, wire, expected_category) in cases {
            assert_eq!(code.as_str(), wire);
            assert_eq!(code.to_string(), wire);
            assert_eq!(code.category(), expected_category);
            assert_eq!(
                code.allows_fast_failover(),
                expected_category.allows_fast_failover()
            );
            assert_eq!(
                code.counts_toward_cooldown(),
                expected_category.counts_toward_cooldown()
            );
            assert_eq!(
                code.is_retryable_by_routing(),
                expected_category.is_retryable_by_routing()
            );
            assert_eq!(code.is_client_error(), expected_category.is_client_error());

            let json = serde_json::to_string(&code).unwrap();
            assert_eq!(json, format!("\"{wire}\""));
            assert_eq!(serde_json::from_str::<TaskErrorCode>(&json).unwrap(), code);
        }

        // Unrecognized future error codes decode into Unknown.
        assert_eq!(
            serde_json::from_str::<TaskErrorCode>(r#""future_gpu_thermal_throttle""#).unwrap(),
            TaskErrorCode::Unknown
        );
    }

    #[test]
    fn task_error_roundtrip_effective_category_and_std_error() {
        let mut err = TaskError::new(TaskErrorCode::SlotBusy, "all tts slots occupied");
        assert_eq!(err.category, Some(TaskErrorCategory::CapacityOrState));
        assert_eq!(err.effective_category(), TaskErrorCategory::CapacityOrState);
        assert!(err.allows_fast_failover());
        assert!(!err.counts_toward_cooldown());
        assert!(err.is_retryable_by_routing());
        assert!(!err.is_client_error());
        assert_eq!(err.to_string(), "slot_busy: all tts slots occupied");
        let _: &dyn std::error::Error = &err;

        // Omitted optional fields stay absent on the wire.
        let minimal_json = serde_json::to_string(&err).unwrap();
        assert!(!minimal_json.contains("details"));
        assert!(!minimal_json.contains("retry_after_ms"));

        err.details = Some(serde_json::json!({ "active_slots": 4 }));
        err.retry_after_ms = Some(250);
        let full_json = serde_json::to_string(&err).unwrap();
        let decoded: TaskError = serde_json::from_str(&full_json).unwrap();
        assert_eq!(decoded, err);

        // Older peer receiving an unknown future code uses wire category for policy.
        let future_wire = r#"{
            "code": "future_rate_limited",
            "category": "capacity_or_state",
            "message": "node temporarily busy",
            "extra_field": 123
        }"#;
        let future_err: TaskError = serde_json::from_str(future_wire).unwrap();
        assert_eq!(future_err.code, TaskErrorCode::Unknown);
        assert_eq!(
            future_err.effective_category(),
            TaskErrorCategory::CapacityOrState
        );
        assert!(future_err.allows_fast_failover());
        assert!(!future_err.counts_toward_cooldown());

        // Missing wire category falls back to code.category().
        let no_cat_wire = r#"{"code":"invalid_input","message":"bad speed"}"#;
        let no_cat: TaskError = serde_json::from_str(no_cat_wire).unwrap();
        assert_eq!(no_cat.category, None);
        assert_eq!(
            no_cat.effective_category(),
            TaskErrorCategory::CallerInvalidInput
        );
        assert!(no_cat.is_client_error());
    }

    #[test]
    fn known_task_error_code_ignores_conflicting_wire_category_while_unknown_uses_it() {
        let spoofed_direct = TaskError {
            code: TaskErrorCode::EngineCrashed,
            category: Some(TaskErrorCategory::CapacityOrState),
            message: "worker crashed".to_owned(),
            details: None,
            retry_after_ms: None,
        };
        assert_eq!(
            spoofed_direct.effective_category(),
            TaskErrorCategory::ExecutionFailure
        );
        assert!(spoofed_direct.counts_toward_cooldown());
        assert!(!spoofed_direct.allows_fast_failover());
        assert!(spoofed_direct.is_retryable_by_routing());
        assert!(!spoofed_direct.is_client_error());

        let spoofed_wire: TaskError = serde_json::from_str(
            r#"{
                "code": "engine_crashed",
                "category": "capacity_or_state",
                "message": "segfault"
            }"#,
        )
        .unwrap();
        assert_eq!(
            spoofed_wire.effective_category(),
            TaskErrorCategory::ExecutionFailure
        );
        assert!(spoofed_wire.counts_toward_cooldown());
        assert!(!spoofed_wire.allows_fast_failover());

        let spoofed_invalid_input: TaskError = serde_json::from_str(
            r#"{
                "code": "invalid_input",
                "category": "capacity_or_state",
                "message": "bad param"
            }"#,
        )
        .unwrap();
        assert_eq!(
            spoofed_invalid_input.effective_category(),
            TaskErrorCategory::CallerInvalidInput
        );
        assert!(spoofed_invalid_input.is_client_error());
        assert!(!spoofed_invalid_input.allows_fast_failover());
        assert!(!spoofed_invalid_input.counts_toward_cooldown());

        for wire_cat in [
            TaskErrorCategory::CapacityOrState,
            TaskErrorCategory::ExecutionFailure,
            TaskErrorCategory::CallerInvalidInput,
            TaskErrorCategory::AuthorizationOrCancelled,
        ] {
            let err = TaskError {
                code: TaskErrorCode::Unknown,
                category: Some(wire_cat),
                message: "future code".to_owned(),
                details: None,
                retry_after_ms: None,
            };
            assert_eq!(err.effective_category(), wire_cat);
        }

        let unknown_no_cat = TaskError {
            code: TaskErrorCode::Unknown,
            category: None,
            message: "future code without category".to_owned(),
            details: None,
            retry_after_ms: None,
        };
        assert_eq!(
            unknown_no_cat.effective_category(),
            TaskErrorCategory::ExecutionFailure
        );
    }

    #[test]
    fn hello_reject_code_json_and_suggested_exit_codes() {
        let cases = [
            (
                HelloRejectCode::ProtocolVersionMismatch,
                "protocol_version_mismatch",
                Some(10),
            ),
            (HelloRejectCode::WorkerDisabled, "worker_disabled", None),
            (HelloRejectCode::WorkerRevoked, "worker_revoked", Some(11)),
            (
                HelloRejectCode::WorkerQuotaExceeded,
                "worker_quota_exceeded",
                None,
            ),
            (
                HelloRejectCode::EntitlementConflict,
                "entitlement_conflict",
                None,
            ),
            (HelloRejectCode::InvalidHello, "invalid_hello", None),
            (HelloRejectCode::ServerBusy, "server_busy", None),
            (HelloRejectCode::Unknown, "unknown", None),
        ];

        for (code, wire, expected_exit) in cases {
            assert_eq!(code.suggested_exit_code(), expected_exit);
            let json = serde_json::to_string(&code).unwrap();
            assert_eq!(json, format!("\"{wire}\""));
            assert_eq!(
                serde_json::from_str::<HelloRejectCode>(&json).unwrap(),
                code
            );
        }

        assert_eq!(
            serde_json::from_str::<HelloRejectCode>(r#""future_reject_code""#).unwrap(),
            HelloRejectCode::Unknown
        );
    }

    #[test]
    fn task_cancel_reason_json_roundtrip_and_forward_compat() {
        let cases = [
            (TaskCancelReason::CallerDisconnected, "caller_disconnected"),
            (TaskCancelReason::ExecutionTimeout, "execution_timeout"),
            (TaskCancelReason::AdminForceCancel, "admin_force_cancel"),
            (
                TaskCancelReason::ReconnectGraceExpired,
                "reconnect_grace_expired",
            ),
            (TaskCancelReason::PlatformRestarted, "platform_restarted"),
            (
                TaskCancelReason::EntitlementDowngraded,
                "entitlement_downgraded",
            ),
            (TaskCancelReason::WorkerShuttingDown, "worker_shutting_down"),
            (TaskCancelReason::Unknown, "unknown"),
        ];

        for (reason, wire) in cases {
            let json = serde_json::to_string(&reason).unwrap();
            assert_eq!(json, format!("\"{wire}\""));
            assert_eq!(
                serde_json::from_str::<TaskCancelReason>(&json).unwrap(),
                reason
            );
        }

        assert_eq!(
            serde_json::from_str::<TaskCancelReason>(r#""future_cancel_reason""#).unwrap(),
            TaskCancelReason::Unknown
        );
    }
}
