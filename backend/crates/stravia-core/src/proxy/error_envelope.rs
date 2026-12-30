//! 推理代理的公开失败契约，不与管理面的 ErrorEnvelope 共用提交语义。
use crate::{
    instance_window::WindowError,
    interaction_observation::{FailureDiagnostic, redact_text},
};
use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use stravia_runtime_contract::protocol::ids::Protocol;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorSource {
    Platform,
    Upstream,
}

// 单一双向词表。插件可扩展错误码，无需把每个新码加入入口白名单。
macro_rules! codes {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub(crate) enum CanonicalErrorCode {
            $($variant,)+
            Redaction(&'static str),
            Extension(String),
        }
        impl CanonicalErrorCode {
            pub(crate) fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $name,)+
                    Self::Redaction(name) => name,
                    Self::Extension(name) => name,
                }
            }
        }
        impl From<&str> for CanonicalErrorCode {
            fn from(name: &str) -> Self {
                match name {
                    $($name => Self::$variant,)+
                    _ => match stravia_runtime_contract::redaction::canonical_redaction_error_code(name) {
                        Some(code) => Self::Redaction(code),
                        None if safe_code(name) => Self::Extension(name.to_owned()),
                        None => Self::InternalError,
                    }
                }
            }
        }
    };
}

fn safe_code(code: &str) -> bool {
    (1..=128).contains(&code.len())
        && code
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        && redact_text(code) == code
}

codes! {
    AccountHeld => "account_held", ProviderAccountHeld => "provider_account_held",
    ModelStreamIncomplete => "model_stream_incomplete", UpstreamStreamIncomplete => "upstream_stream_incomplete",
    ReferenceImageLimitExceeded => "reference_image_limit_exceeded", TransparentBackgroundUnsupported => "transparent_background_unsupported",
    RoutePurposeUnconfigured => "route_purpose_unconfigured", RouteSchedulingUnavailable => "route_scheduling_unavailable",
    UnexpectedCompactionTerminal => "unexpected_compaction_terminal", UpstreamStatus => "upstream_status",
    VendorPluginTrapped => "vendor_plugin_trapped", VendorPublicationMissing => "vendor_publication_missing",
    VendorResourceExhausted => "vendor_resource_exhausted", VendorSnapshotChanged => "vendor_snapshot_changed",
    ContentFiltered => "content_filtered", StreamError => "stream_error", ResponseFailed => "response_failed",
    AuthorizationError => "authorization_error", NotFoundError => "not_found_error", QuotaExceeded => "quota_exceeded",
    RateLimitError => "rate_limit_error", ServiceUnavailable => "service_unavailable", TimeoutError => "timeout",
    ModelNotAvailable => "model_not_available", StreamMidError => "stream_mid_error", UnexpectedEof => "unexpected_eof",
    InvalidJson => "invalid_json", InvalidRequest => "invalid_request",
    UnsupportedMediaType => "unsupported_media_type", RequestTooLarge => "request_too_large",
    UnsupportedFeature => "unsupported_feature", UnsupportedAction => "unsupported_action",
    InvalidAuthentication => "invalid_authentication", AuthenticationError => "authentication_error",
    PermissionDenied => "permission_denied", OriginNotAllowed => "origin_not_allowed",
    NotFound => "not_found", RateLimitExceeded => "rate_limit_exceeded",
    InvalidUpstreamResponse => "invalid_upstream_response", InternalError => "internal_error",
    ServerError => "server_error", RequestTimeout => "request_timeout",
    ResponseInProgress => "response_in_progress", WebsocketConnectionLimitReached => "websocket_connection_limit_reached",
    PreviousResponseNotFound => "previous_response_not_found", ItemReferenceNotFound => "item_reference_not_found",
    ItemReferenceAmbiguous => "item_reference_ambiguous", InvalidSkipInjection => "invalid_skip_injection",
    SealedAgentMessageUnsupported => "sealed_agent_message_unsupported", ToolNamespaceCollision => "tool_namespace_collision",
    WebSearchUnavailable => "web_search_unavailable", InputModalityUnsupported => "input_modality_unsupported",
    NativeImageGenerationUnsupported => "native_image_generation_unsupported",
    CompactionUnsupported => "compaction_unsupported", CompactionTargetMismatch => "compaction_target_mismatch",
    CompactionConflict => "compaction_conflict", CompactionUnavailable => "compaction_unavailable",
    CompactionStorageFailed => "compaction_storage_failed", InvalidCompactionState => "invalid_compaction_state",
    InvalidCompactionResponse => "invalid_compaction_response", InvalidChildReceipts => "invalid_child_receipts",
    HistoryMarkerUnavailable => "history_marker_unavailable", HookFailed => "hook_failed",
    AttachmentIngestFailed => "attachment_ingest_failed", AttachmentDeliveryFailed => "attachment_delivery_failed",
    AllowanceSuspended => "allowance_suspended", ApiKeySpendLimitReached => "api_key_spend_limit_reached",
    ProjectSpendLimitReached => "project_spend_limit_reached", UserSpendLimitReached => "user_spend_limit_reached",
    InstanceWindowExhausted => "instance_window_exhausted", InstanceClockAnomaly => "instance_clock_anomaly",
    InstanceWindowUnavailable => "instance_window_unavailable", TargetRpmExceeded => "target_rpm_exceeded",
    TargetRpmQueueFull => "target_rpm_queue_full", TargetRpmBusy => "target_rpm_busy",
    TargetIneligible => "target_ineligible", TargetDisabled => "target_disabled", TargetPurposeMismatch => "target_purpose_mismatch",
    ModelRoutingHold => "model_routing_hold", ModelNotFound => "model_not_found", ModelUnavailable => "model_unavailable",
    ProviderUnavailable => "provider_unavailable", ApiKeyModelForbidden => "api_key_model_forbidden",
    CapabilityForbidden => "capability_forbidden", PolicyRouteDenied => "policy_route_denied",
    ProtocolLossyRejected => "protocol_lossy_rejected", Cancelled => "cancelled", DeadlineExceeded => "deadline_exceeded",
    VendorRequestInvalid => "vendor_request_invalid", UpstreamInvalidRequest => "upstream_invalid_request",
    UpstreamStreamError => "upstream_stream_error", UpstreamError => "upstream_error", UpstreamRateLimited => "upstream_rate_limited",
    AtomicStateUnavailable => "atomic_state_unavailable", UserPromptAdmissionUnavailable => "user_prompt_admission_unavailable",
    MediaResponseChainInvalid => "media_response_chain_invalid", OutputMediaReconciliationFailed => "output_media_reconciliation_failed",
    OutputMediaIngestFailed => "output_media_ingest_failed", MediaUnderstandingUnavailable => "media_understanding_unavailable",
    WarmupModelUnavailable => "warmup_model_unavailable", MarkerPublishFailed => "marker_publish_failed",
    ContinuationNotFound => "continuation_not_found", ContinuationUnavailable => "continuation_unavailable",
    ContextLengthExceeded => "context_length_exceeded", FirstTokenTimeout => "first_token_timeout",
    ProtectedReasoningRejected => "protected_reasoning_rejected", ProviderAuthError => "provider_auth_error",
    ProviderModelUnavailable => "provider_model_unavailable", RoutePurposeUnavailable => "route_purpose_unavailable",
    SelectionFailed => "selection_failed", UnsupportedParameter => "unsupported_parameter",
    VendorEventLimitExceeded => "vendor_event_limit_exceeded", VendorOperationFailed => "vendor_operation_failed",
    VendorOperationUnsupported => "vendor_operation_unsupported", VendorOutputInvalid => "vendor_output_invalid",
    VendorProviderNotFound => "vendor_provider_not_found", VendorResponseInvalid => "vendor_response_invalid",
    VendorRuntimeFailed => "vendor_runtime_failed", VendorUpstreamFailed => "vendor_upstream_failed",
    BadRequest => "STRAVIA_BAD_REQUEST", Auth => "STRAVIA_AUTH_ERROR", Forbidden => "STRAVIA_FORBIDDEN",
    Rpm => "STRAVIA_RPM_LIMIT", ProjectRpm => "STRAVIA_PROJECT_RPM_LIMIT", UserRpm => "STRAVIA_USER_RPM_LIMIT",
    SpendLimit => "spend_limit", UserSpendLimit => "user_spend_limit", ProjectSpendLimit => "project_spend_limit",
    RpmLimit => "rpm_limit", UserRpmLimit => "user_rpm_limit", ProjectRpmLimit => "project_rpm_limit",
    Spend => "STRAVIA_SPEND_LIMIT", ProjectSpend => "STRAVIA_PROJECT_SPEND_LIMIT", UserSpend => "STRAVIA_USER_SPEND_LIMIT",
    Missing => "STRAVIA_NOT_FOUND", Unsupported => "STRAVIA_PROTOCOL_UNSUPPORTED", Lossy => "STRAVIA_PROTOCOL_LOSSY_REJECTED",
    Upstream => "STRAVIA_UPSTREAM_ERROR", Timeout => "STRAVIA_UPSTREAM_TIMEOUT", Parse => "STRAVIA_STREAM_PARSE_ERROR",
    ClientCancelled => "STRAVIA_CLIENT_CANCELLED", Unavailable => "STRAVIA_SERVICE_UNAVAILABLE", Internal => "STRAVIA_INTERNAL_ERROR",
}

use CanonicalErrorCode as Code;

impl Code {
    fn wire(&self, protocol: Protocol) -> &Self {
        match self {
            Self::Spend | Self::SpendLimit => &Self::ApiKeySpendLimitReached,
            Self::ProjectSpend | Self::ProjectSpendLimit
                if protocol != Protocol::OpenAICompatible =>
            {
                &Self::ProjectSpendLimitReached
            }
            Self::UserSpend | Self::UserSpendLimit => &Self::UserSpendLimitReached,
            _ if protocol != Protocol::OpenResponses => self,
            Self::Auth => &Self::AuthenticationError,
            Self::Forbidden => &Self::PermissionDenied,
            Self::BadRequest => &Self::InvalidRequest,
            Self::Missing => &Self::NotFound,
            Self::Unsupported | Self::Lossy => &Self::UnsupportedFeature,
            Self::Rpm | Self::ProjectRpm | Self::UserRpm => &Self::RateLimitExceeded,
            Self::Upstream | Self::Parse => &Self::InvalidUpstreamResponse,
            Self::Unavailable => &Self::ProviderUnavailable,
            Self::Internal => &Self::InternalError,
            Self::Timeout => &Self::RequestTimeout,
            _ => self,
        }
    }

    fn kind(&self, protocol: Protocol, status: StatusCode) -> &str {
        if protocol == Protocol::AnthropicMessages {
            return match status.as_u16() {
                401 => "authentication_error",
                403 => "permission_error",
                404 => "not_found_error",
                413 => "request_too_large",
                429 => "rate_limit_error",
                529 => "overloaded_error",
                500.. => "api_error",
                _ => "invalid_request_error",
            };
        }
        match self {
            Self::AllowanceSuspended
            | Self::ApiKeySpendLimitReached
            | Self::ProjectSpendLimitReached
            | Self::UserSpendLimitReached => "insufficient_quota",
            Self::InstanceWindowExhausted
            | Self::WebsocketConnectionLimitReached
            | Self::TargetRpmExceeded
            | Self::TargetRpmQueueFull
            | Self::TargetRpmBusy => "rate_limit_error",
            Self::InstanceClockAnomaly
            | Self::InstanceWindowUnavailable
            | Self::CompactionStorageFailed
            | Self::RequestTimeout => "server_error",
            _ if protocol == Protocol::OpenResponses => match self {
                Self::InvalidAuthentication => "authentication_error",
                Self::OriginNotAllowed => "permission_denied",
                Self::UnsupportedFeature
                | Self::InputModalityUnsupported
                | Self::SealedAgentMessageUnsupported
                | Self::ToolNamespaceCollision
                | Self::InvalidJson
                | Self::NativeImageGenerationUnsupported => "invalid_request",
                _ => self.as_str(),
            },
            _ if self.as_str().starts_with("STRAVIA_") => self.as_str(),
            _ if status.is_server_error() => "server_error",
            _ if status == StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
            _ => "invalid_request_error",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProtocolErrorEnvelope {
    pub status: StatusCode,
    pub code: Code,
    pub source: ErrorSource,
    pub message: String,
    pub param: Option<&'static str>,
    pub retry_after_secs: Option<u64>,
    pub recovery_meta: Option<WindowError>,
    pub upstream_code: Option<String>,
}

impl ProtocolErrorEnvelope {
    pub(crate) fn new(status: StatusCode, code: impl Into<Code>, message: &str) -> Self {
        let code = code.into();
        let message = match code {
            Code::Internal | Code::InternalError | Code::HookFailed => {
                "Internal server error.".into()
            }
            Code::Upstream
            | Code::Parse
            | Code::VendorPluginTrapped
            | Code::VendorRuntimeFailed => "Upstream request failed.".into(),
            _ if status.is_server_error() && message.contains(['\n', '\r']) => {
                "Internal server error.".into()
            }
            _ => redact_text(message),
        };
        Self {
            status,
            code,
            message,
            source: ErrorSource::Platform,
            param: None,
            retry_after_secs: None,
            recovery_meta: None,
            upstream_code: None,
        }
    }

    pub(crate) fn to_failure_diagnostic(&self) -> FailureDiagnostic {
        FailureDiagnostic {
            source: Some(
                match self.source {
                    ErrorSource::Platform => "platform",
                    ErrorSource::Upstream => "upstream",
                }
                .into(),
            ),
            code: Some(self.code.as_str().into()),
            message: Some(self.message.clone()),
            status_code: Some(self.status.as_u16()),
            upstream_code: self.upstream_code.clone().filter(|code| safe_code(code)),
        }
    }

    pub(crate) fn body(&self, protocol: Protocol) -> Value {
        let code = self.code.wire(protocol);
        let name = code.as_str();
        let kind = code.kind(protocol, self.status);
        let mut body = match protocol {
            Protocol::GoogleGemini => {
                let status = match self.status.as_u16() {
                    401 => "UNAUTHENTICATED",
                    403 => "PERMISSION_DENIED",
                    404 => "NOT_FOUND",
                    409 => "ABORTED",
                    429 => "RESOURCE_EXHAUSTED",
                    499 => "CANCELLED",
                    502 | 503 => "UNAVAILABLE",
                    504 => "DEADLINE_EXCEEDED",
                    500.. => "INTERNAL",
                    _ => "INVALID_ARGUMENT",
                };
                json!({"error":{"code":self.status.as_u16(), "status":status,"message":self.message,"details":[{"reason":name}]}})
            }
            Protocol::AnthropicMessages => {
                json!({"type":"error","error":{"type":kind,"message":self.message,"code":name}})
            }
            _ => {
                json!({"error":{"type":kind,"message":self.message,"code":name,"param":self.param}})
            }
        };
        if matches!(code, Code::Redaction(_)) {
            body["error"]["retryable"] = false.into();
        }
        if let Some(WindowError::Exhausted { at_ms, retry_after }) = self.recovery_meta {
            body["error"]["earliest_release_at_ms"] = at_ms.into();
            body["error"]["retry_after_seconds"] = retry_after.into();
        }
        body
    }

    pub(crate) fn response(self, protocol: Protocol) -> Response {
        let mut response = (self.status, Json(self.body(protocol))).into_response();
        if let Some(seconds) = self.retry_after_secs {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, seconds.into());
        }
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        response
            .extensions_mut()
            .insert(self.to_failure_diagnostic());
        response.extensions_mut().insert(self);
        response
    }
}

impl From<crate::error::GatewayError> for ProtocolErrorEnvelope {
    fn from(error: crate::error::GatewayError) -> Self {
        use crate::error::GatewayError;
        let mut envelope = Self::new(error.http_status(), error.stable_code(), &error.message());
        match error {
            GatewayError::PrincipalRpmExceeded { retry_after_secs }
            | GatewayError::ProjectRpmExceeded { retry_after_secs }
            | GatewayError::UserRpmExceeded { retry_after_secs } => {
                envelope.retry_after_secs = Some(retry_after_secs)
            }
            GatewayError::UpstreamStatus { .. }
            | GatewayError::UpstreamTimeout { .. }
            | GatewayError::StreamParseError { .. } => envelope.source = ErrorSource::Upstream,
            _ => {}
        }
        envelope
    }
}

impl From<WindowError> for ProtocolErrorEnvelope {
    fn from(window: WindowError) -> Self {
        let mut envelope = Self::new(
            StatusCode::from_u16(window.status()).expect("window status"),
            window.code(),
            &window.to_string(),
        );
        envelope.recovery_meta = Some(window);
        if let WindowError::Exhausted { retry_after, .. } = window {
            envelope.retry_after_secs = Some(retry_after);
        }
        envelope
    }
}

/// 已净化的原生上游正文；仅有上游状态码的合成响应仍须投影。
#[derive(Clone)]
pub(crate) struct RawUpstreamBody;

#[derive(Clone)]
struct Projected(Protocol);

// 仅从类型化错误投影；诊断可能含有内部细节，不可反向构造公开消息。
pub(crate) fn project(mut response: Response, protocol: Protocol) -> Response {
    if response.status().as_u16() < 400
        || response
            .extensions()
            .get::<Projected>()
            .is_some_and(|p| p.0 == protocol)
    {
        return response;
    }
    if response.extensions().get::<RawUpstreamBody>().is_some()
        && matches!(
            protocol,
            Protocol::OpenResponses | Protocol::OpenAICompatible
        )
    {
        return response;
    }
    let error = if let Some(window) = response.extensions().get::<WindowError>().copied() {
        ProtocolErrorEnvelope::from(window)
    } else if let Some(error) = response.extensions_mut().remove::<ProtocolErrorEnvelope>() {
        error
    } else {
        return response;
    };
    let mut projected = error.response(protocol);
    for name in [
        header::RETRY_AFTER,
        header::CACHE_CONTROL,
        header::HeaderName::from_static("x-request-id"),
    ] {
        if let Some(value) = response.headers().get(&name) {
            projected.headers_mut().insert(name, value.clone());
        }
    }
    projected
        .extensions_mut()
        .extend(std::mem::take(response.extensions_mut()));
    projected.extensions_mut().remove::<RawUpstreamBody>();
    projected.extensions_mut().insert(Projected(protocol));
    projected
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[test]
    fn redaction_request_errors_keep_distinct_non_retryable_codes() {
        use stravia_runtime_contract::{
            model_turn::ModelTurnError,
            redaction::{
                RedactionError::*, outbound_restore_error, redaction_error_classification,
            },
        };
        for (error, name) in [
            (MalformedEncodedText, "redaction_malformed_encoded_text"),
            (UnredactableJsonKey, "redaction_unredactable_json_key"),
            (
                UnredactableAgentRoutingHeader,
                "redaction_unredactable_agent_routing_header",
            ),
            (
                InvalidToolResultContentKind,
                "redaction_invalid_tool_result_content_kind",
            ),
            (SerializationFailed, "redaction_serialization_failed"),
        ] {
            let turn = ModelTurnError::from(error);
            assert_eq!(turn.code, name);
            let (_, status) = redaction_error_classification(&turn.code).unwrap();
            assert_eq!(status, 422);
            let envelope = ProtocolErrorEnvelope::new(
                StatusCode::from_u16(status).unwrap(),
                turn.code.as_str(),
                &turn.message,
            );
            assert_eq!(envelope.code, Code::Redaction(name));
            let body = envelope.body(Protocol::OpenResponses);
            assert_eq!(body["error"]["code"], name);
            assert_eq!(body["error"]["retryable"], false);
            assert_eq!(body["error"]["message"], error.to_string());
            assert_eq!(
                outbound_restore_error(error).code,
                "reversible_redaction_failed"
            );
        }
    }

    #[test]
    fn internal_diagnostics_do_not_become_client_messages() {
        let mut response = ProtocolErrorEnvelope::from(crate::error::GatewayError::internal(
            anyhow::anyhow!("internal detail"),
        ))
        .response(Protocol::OpenAICompatible);
        response
            .extensions_mut()
            .insert(FailureDiagnostic::platform(
                "STRAVIA_INTERNAL_ERROR",
                "private trace",
                500,
            ));
        let response = project(response, Protocol::OpenResponses);
        let error = response
            .extensions()
            .get::<ProtocolErrorEnvelope>()
            .unwrap();
        assert_eq!(error.message, "Internal server error.");
        assert_eq!(
            error.body(Protocol::OpenResponses)["error"]["code"],
            "internal_error"
        );
    }

    #[test]
    fn chat_quota_keeps_project_type_and_distinct_user_and_key_codes() {
        use crate::error::GatewayError;
        for (error, code) in [
            (
                GatewayError::UserSpendLimitReached,
                "user_spend_limit_reached",
            ),
            (
                GatewayError::ApiKeySpendLimitReached,
                "api_key_spend_limit_reached",
            ),
        ] {
            let error = ProtocolErrorEnvelope::from(error);
            let body = error.body(Protocol::OpenAICompatible);
            assert_eq!(body["error"]["type"], "insufficient_quota");
            assert_eq!(body["error"]["code"], code);
            assert!(error.retry_after_secs.is_none());
        }
        let error = ProtocolErrorEnvelope::from(GatewayError::ProjectSpendLimitReached);
        assert_eq!(
            error.body(Protocol::OpenAICompatible)["error"]["type"],
            "STRAVIA_PROJECT_SPEND_LIMIT"
        );
    }

    #[test]
    fn google_rpc_status_and_diagnostic_are_independent() {
        for (number, status) in [
            (400, "INVALID_ARGUMENT"),
            (401, "UNAUTHENTICATED"),
            (403, "PERMISSION_DENIED"),
            (404, "NOT_FOUND"),
            (409, "ABORTED"),
            (429, "RESOURCE_EXHAUSTED"),
            (499, "CANCELLED"),
            (500, "INTERNAL"),
            (503, "UNAVAILABLE"),
            (504, "DEADLINE_EXCEEDED"),
        ] {
            let mut error = ProtocolErrorEnvelope::new(
                StatusCode::from_u16(number).unwrap(),
                Code::UpstreamError,
                "Failure",
            );
            error.source = ErrorSource::Upstream;
            error.upstream_code = Some("provider_rejected".into());
            let body = error.body(Protocol::GoogleGemini);
            assert_eq!(body["error"]["status"], status);
            assert_eq!(body["error"]["code"], number);
            assert_eq!(body["error"]["details"][0]["reason"], "upstream_error");
            assert!(!body.to_string().contains("provider_rejected"));
            assert_eq!(
                error.to_failure_diagnostic().upstream_code.as_deref(),
                Some("provider_rejected")
            );
            error.upstream_code = Some("private stack trace\nline".into());
            assert!(error.to_failure_diagnostic().upstream_code.is_none());
        }
    }

    #[tokio::test]
    async fn repeated_projection_preserves_observed_body_stream() {
        for response in [
            ProtocolErrorEnvelope::new(StatusCode::BAD_REQUEST, Code::InvalidRequest, "failed")
                .response(Protocol::OpenAICompatible),
            WindowError::Exhausted {
                at_ms: 1,
                retry_after: 7,
            }
            .response(Protocol::OpenResponses.into()),
        ] {
            let mut response = project(response, Protocol::OpenResponses);
            *response.body_mut() = axum::body::Body::from("observed");
            let response = project(response, Protocol::OpenResponses);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap(),
                "observed"
            );
        }
    }

    #[tokio::test]
    async fn recovery_survives_protocol_projection() {
        for protocol in [
            Protocol::OpenResponses,
            Protocol::OpenAICompatible,
            Protocol::AnthropicMessages,
            Protocol::GoogleGemini,
        ] {
            let window = WindowError::Exhausted {
                at_ms: 12345,
                retry_after: 7,
            };
            let response = project(window.response(protocol.into()), protocol);
            assert_eq!(response.headers()[header::RETRY_AFTER], "7");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let envelope = response
                .extensions()
                .get::<ProtocolErrorEnvelope>()
                .unwrap();
            assert_eq!(envelope.retry_after_secs, Some(7));
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap())
                    .unwrap();
            assert_eq!(body["error"]["earliest_release_at_ms"], 12345);
            assert_eq!(body["error"]["retry_after_seconds"], 7);
        }
    }
}
