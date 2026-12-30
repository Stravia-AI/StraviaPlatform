use super::*;
use crate::proxy::error_envelope::{
    CanonicalErrorCode as Code, ErrorSource, ProtocolErrorEnvelope,
};
use stravia_runtime_contract::protocol::ids::Protocol;

pub(super) fn composition_error_response(
    error: crate::tool_composition::CompositionError,
    ingress: ProtocolId,
) -> Response {
    use crate::tool_composition::CompositionError;
    match error {
        CompositionError::Admission(error) => error.response(ingress.protocol.into()),
        CompositionError::Cancelled => coded_error_response(
            StatusCode::from_u16(499).expect("valid cancellation status"),
            "cancelled",
            "Request cancelled",
        ),
        CompositionError::Invalid(message) => {
            coded_error_response(StatusCode::BAD_REQUEST, "invalid_child_receipts", message)
        }
        CompositionError::Marker(error) => coded_error_response_with_diagnostic(
            StatusCode::INTERNAL_SERVER_ERROR,
            "history_marker_unavailable",
            "History marker unavailable",
            &error.to_string(),
        ),
    }
}

pub(super) fn render_completion_failure(
    failure: CompletionFailure,
    ingress: ProtocolId,
    is_stream: bool,
) -> Response {
    match failure {
        CompletionFailure::Composition(error) => composition_error_response(error, ingress),
        CompletionFailure::Control(control) => render_hook_control(*control, ingress, is_stream),
        CompletionFailure::Hook(message) | CompletionFailure::AfterCommit(message) => {
            hook_failure_response(message)
        }
    }
}

pub(super) fn render_hook_control(
    control: stravia_runtime_contract::hook::HookControl,
    ingress: ProtocolId,
    is_stream: bool,
) -> Response {
    match control {
        stravia_runtime_contract::hook::HookControl::Continue => {
            error_response(500, "invalid hook control state")
        }
        stravia_runtime_contract::hook::HookControl::Respond(response) => {
            let mut delivery = if is_stream {
                DeliveryAdapter::buffered_stream(ingress, Some(ingress))
            } else {
                DeliveryAdapter::non_stream(ingress, Some(ingress))
            };
            delivery
                .deliver_canonical(&response, StatusCode::OK)
                .response
        }
        stravia_runtime_contract::hook::HookControl::Reject(rejection) => {
            let status =
                StatusCode::from_u16(rejection.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            coded_error_response(status, &rejection.code, &rejection.message)
        }
        stravia_runtime_contract::hook::HookControl::StreamAbort { message } => {
            error_response(500, &message)
        }
    }
}

pub(super) fn generation_rejection(
    error: crate::generation_chain::BeginError,
) -> Box<PreAdmissionRejection> {
    let code = error.to_string();
    Box::new(PreAdmissionRejection {
        stage: "protocol",
        response: generation_error_response(&code, &code),
        code,
    })
}

pub(super) fn generation_error_response(code: &str, message: &str) -> Response {
    let status = compaction_status(&Code::from(code)).unwrap_or(StatusCode::BAD_REQUEST);
    coded_error_response(status, code, message)
}

fn compaction_status(code: &Code) -> Option<StatusCode> {
    match code {
        Code::CompactionStorageFailed => Some(StatusCode::SERVICE_UNAVAILABLE),
        Code::CompactionUnsupported
        | Code::CompactionTargetMismatch
        | Code::InvalidCompactionState
        | Code::CompactionConflict => Some(StatusCode::BAD_REQUEST),
        _ => None,
    }
}

pub(super) fn coded_error_response(status: StatusCode, code: &str, message: &str) -> Response {
    coded_error_response_with_diagnostic(status, code, message, message)
}

fn coded_error_response_with_diagnostic(
    status: StatusCode,
    code: &str,
    public_message: &str,
    diagnostic_message: &str,
) -> Response {
    let mut response = ProtocolErrorEnvelope::new(status, code, public_message)
        .response(Protocol::OpenAICompatible);
    if diagnostic_message != public_message
        && let Some(diagnostic) = response
            .extensions_mut()
            .get_mut::<crate::interaction_observation::FailureDiagnostic>()
    {
        diagnostic.message = Some(crate::interaction_observation::redact_text(
            diagnostic_message,
        ));
    }
    response
}

pub(super) fn attachment_ingest_error_response(
    error: stravia_runtime_contract::artifact::ArtifactError,
) -> Response {
    let mapping = crate::agent::artifact::artifact_error_mapping(&error);
    coded_error_response_with_diagnostic(
        StatusCode::from_u16(mapping.status).expect("Artifact error has a valid status"),
        "attachment_ingest_failed",
        &mapping.public_message,
        &mapping.diagnostic_message,
    )
}

pub(super) fn inference_access_error_response(error: GatewayError) -> Response {
    match error {
        GatewayError::Unauthorized {
            reason: AuthFailure::Expired,
        } => ProtocolErrorEnvelope::from(error).response(Protocol::OpenAICompatible),
        GatewayError::Unauthorized { .. } => error_response(401, "invalid api key"),
        GatewayError::Forbidden {
            reason: AccessDenial::ModelNotAllowed,
        } => error_response(403, "api key not allowed for this model"),
        _ => ProtocolErrorEnvelope::from(error).response(Protocol::OpenAICompatible),
    }
}

pub(crate) fn error_response(status: u16, message: &str) -> Response {
    let err: GatewayError = match status {
        400 => GatewayError::bad_request("bad_request", message),
        401 => GatewayError::Unauthorized {
            reason: AuthFailure::Invalid,
        },
        403 => GatewayError::Forbidden {
            reason: crate::error::AccessDenial::Custom(message.to_string()),
        },
        404 => GatewayError::ModelNotFound {
            model: message.to_string(),
        },
        429 => GatewayError::upstream_status("unknown", 429, Some(message.to_string())),
        503 => GatewayError::provider_unavailable("unknown", message),
        502 => GatewayError::upstream_status("unknown", 502, Some(message.to_string())),
        499 => GatewayError::ClientCancelled,
        _ => GatewayError::Internal {
            source: anyhow::anyhow!("{}", message),
        },
    };
    ProtocolErrorEnvelope::from(err).response(Protocol::OpenAICompatible)
}

pub(crate) fn hook_failure_response(error: impl std::fmt::Display) -> Response {
    let error = crate::interaction_observation::redact_text(&error.to_string());
    tracing::error!(error = %error, "inference hook failed");
    coded_error_response_with_diagnostic(
        StatusCode::INTERNAL_SERVER_ERROR,
        "hook_failed",
        "Internal server error.",
        &error,
    )
}

pub(super) fn model_turn_error_outcome(
    error: stravia_runtime_contract::model_turn::ModelTurnError,
) -> RoundOutcome {
    buffered_response(model_turn_error_response(error))
}

pub(super) fn compaction_stream_error_outcome(
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
    error: &stravia_runtime_contract::protocol::ir::AiError,
) -> Option<RoundOutcome> {
    if !stravia_protocol_codec::codec::compaction::native_compaction_requested(request) {
        return None;
    }
    let raw = error.raw.as_ref()?;
    let upstream = raw
        .pointer("/response/error")
        .or_else(|| raw.get("error"))?;
    if stravia_runtime_contract::redaction::is_canonical_redaction_error_object(upstream) {
        return None;
    }
    let mut body = serde_json::json!({ "error": upstream });
    stravia_runtime_contract::redaction::strip_platform_redaction_marker_value(&mut body);
    crate::interaction_observation::redact_value(&mut body);
    let mut failure = stravia_runtime_contract::model_turn::ModelTurnError::new(
        "upstream_stream_error",
        error.message.clone(),
    );
    failure.upstream_status = error.status_code.filter(|status| *status >= 400);
    failure.upstream_body = Some(Box::new(body));
    Some(model_turn_error_outcome(failure))
}

pub(super) fn model_turn_error_status(
    error: &stravia_runtime_contract::model_turn::ModelTurnError,
) -> StatusCode {
    if error.upstream_body.is_some() {
        return error
            .upstream_status
            .and_then(|status| StatusCode::from_u16(status).ok())
            .unwrap_or(StatusCode::BAD_GATEWAY);
    }
    if let Some(status) = error
        .upstream_status
        .and_then(|status| StatusCode::from_u16(status).ok())
    {
        return status;
    }
    let code = Code::from(error.code.as_str());
    if let Some(status) = compaction_status(&code) {
        return status;
    }
    match code {
        Code::Cancelled => StatusCode::from_u16(499).expect("valid cancellation status"),
        Code::DeadlineExceeded => StatusCode::GATEWAY_TIMEOUT,
        Code::ModelNotFound | Code::Missing => StatusCode::NOT_FOUND,
        Code::ModelUnavailable
        | Code::ProviderUnavailable
        | Code::TargetIneligible
        | Code::ModelRoutingHold
        | Code::TargetRpmQueueFull => StatusCode::SERVICE_UNAVAILABLE,
        Code::TargetRpmExceeded | Code::TargetRpmBusy | Code::AllowanceSuspended => {
            StatusCode::TOO_MANY_REQUESTS
        }
        Code::InputModalityUnsupported
        | Code::NativeImageGenerationUnsupported
        | Code::VendorRequestInvalid
        | Code::UpstreamInvalidRequest
        | Code::SealedAgentMessageUnsupported
        | Code::ToolNamespaceCollision
        | Code::InvalidRequest => StatusCode::BAD_REQUEST,
        Code::ProtocolLossyRejected | Code::Lossy => StatusCode::UNPROCESSABLE_ENTITY,
        Code::ApiKeyModelForbidden | Code::CapabilityForbidden | Code::Forbidden => {
            StatusCode::FORBIDDEN
        }
        Code::Auth => StatusCode::UNAUTHORIZED,
        Code::Redaction(code) => {
            stravia_runtime_contract::redaction::redaction_error_classification(code)
                .and_then(|(_, status)| StatusCode::from_u16(status).ok())
                .unwrap_or(StatusCode::BAD_GATEWAY)
        }
        _ => StatusCode::BAD_GATEWAY,
    }
}

pub(super) fn model_turn_public_message(
    error: &stravia_runtime_contract::model_turn::ModelTurnError,
    status: StatusCode,
) -> &str {
    if error.code == "attachment_ingest_failed" && status.is_server_error() {
        return crate::agent::artifact::ARTIFACT_STORAGE_FAILURE_MESSAGE;
    }
    if error.code == "STRAVIA_FORBIDDEN" && error.message == "access to this model is not permitted"
    {
        return "api key not allowed for this model";
    }
    &error.message
}

pub(super) fn model_turn_error_response(
    error: stravia_runtime_contract::model_turn::ModelTurnError,
) -> Response {
    let status = model_turn_error_status(&error);
    // 上游同名错误不具备本地脱敏失败的不可重试语义。
    let mut code = Code::from(error.code.as_str());
    let upstream_redaction = matches!(code, Code::Redaction(_))
        && (error.upstream_body.is_some()
            || error.upstream_status.is_some()
            || error.upstream_error_kind.is_some()
            || error.retry_after_secs.is_some());
    if upstream_redaction {
        code = Code::Upstream;
    }
    let mut envelope =
        ProtocolErrorEnvelope::new(status, code, model_turn_public_message(&error, status));
    envelope.retry_after_secs = error.retry_after_secs;
    if matches!(
        envelope.code,
        Code::TargetRpmExceeded
            | Code::TargetRpmQueueFull
            | Code::TargetRpmBusy
            | Code::Redaction(_)
    ) {
        return envelope.response(Protocol::OpenAICompatible);
    }
    if let Some(mut body) = error.upstream_body {
        crate::interaction_observation::redact_value(&mut body);
        envelope.source = ErrorSource::Upstream;
        envelope.upstream_code = crate::interaction_observation::upstream_body_code(&body);
        // 保留已经净化的原生错误（如 compaction），其他入口用信封重新投影。
        let mut response = (status, axum::Json(body)).into_response();
        response
            .extensions_mut()
            .insert(envelope.to_failure_diagnostic());
        response.extensions_mut().insert(envelope);
        response
            .extensions_mut()
            .insert(crate::proxy::error_envelope::RawUpstreamBody);
        response
            .extensions_mut()
            .insert(crate::model_turn::UpstreamErrorResponse);
        return response;
    }
    if matches!(envelope.code, Code::AttachmentIngestFailed) && status.is_server_error() {
        return coded_error_response_with_diagnostic(
            status,
            &error.code,
            &envelope.message,
            &error.message,
        );
    }
    if error.upstream_status.is_some() || upstream_redaction {
        envelope.source = ErrorSource::Upstream;
        let mut response = envelope.response(Protocol::OpenAICompatible);
        response
            .extensions_mut()
            .insert(crate::model_turn::UpstreamErrorResponse);
        return response;
    }
    envelope.response(Protocol::OpenAICompatible)
}

pub(super) fn model_turn_execute_failure(
    ctx: &RequestContext,
    error: stravia_runtime_contract::model_turn::ModelTurnError,
) -> Response {
    let admission = ctx.extensions.get::<Arc<InferenceAdmission>>();
    if let Some(admission) = &admission
        && !ctx.cancellation.is_cancelled()
        && !ctx.deadline.is_exceeded()
    {
        admission.reject_before_dispatch();
    }
    if let Some(rejection) = admission.and_then(|admission| admission.rejection()) {
        if let Some(observer) = ctx
            .extensions
            .get::<crate::interaction_observation::RunObserver>()
        {
            observer.mark_rejected_before_target();
        }
        return rejection.response(ctx.ingress_protocol.protocol.into());
    }
    model_turn_error_response(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_rejections_distinguish_storage_from_invalid_state() {
        use crate::{compaction::CompactionError, generation_chain::BeginError};
        use stravia_runtime_contract::model_turn::ModelTurnError;

        for (error, expected) in [
            (CompactionError::Storage, StatusCode::SERVICE_UNAVAILABLE),
            (CompactionError::Invalid, StatusCode::BAD_REQUEST),
            (CompactionError::Conflict, StatusCode::BAD_REQUEST),
        ] {
            let code = error.code();
            assert_eq!(generation_error_response(code, code).status(), expected);
            assert_eq!(
                model_turn_error_status(&ModelTurnError::new(code, code)),
                expected
            );
        }
        let rejected = generation_rejection(BeginError::CompactionUnavailable);
        assert_eq!(rejected.response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(rejected.code, "compaction_unavailable");
    }

    #[tokio::test]
    async fn offline_search_hook_rejection_preserves_422_and_unsupported_feature() {
        use stravia_runtime_contract::hook::{HookControl, HookRejection};
        use stravia_runtime_contract::protocol::ids::{
            ANTHROPIC_MESSAGES_2023_06_01, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            OPEN_RESPONSES_2026_04_24, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        };

        for ingress in [
            OPEN_RESPONSES_2026_04_24,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            ANTHROPIC_MESSAGES_2023_06_01,
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        ] {
            let control = HookControl::Reject(HookRejection {
                status: 422,
                code: "unsupported_feature".into(),
                message: "Offline search unavailable (external_web_access=false)".into(),
            });
            let response = crate::proxy::error_envelope::project(
                render_hook_control(control, ingress, false),
                ingress.protocol,
            );
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let body: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap(),
            )
            .unwrap();
            let error = &body["error"];
            if ingress.protocol == Protocol::GoogleGemini {
                assert_eq!(error["code"], 422);
                assert_eq!(error["status"], "INVALID_ARGUMENT");
                assert_eq!(error["details"][0]["reason"], "unsupported_feature");
            } else {
                assert_eq!(error["code"], "unsupported_feature");
                if ingress.protocol == Protocol::AnthropicMessages {
                    assert_eq!(body["type"], "error");
                }
                if ingress.protocol == Protocol::OpenResponses {
                    assert_eq!(error["type"], "invalid_request");
                } else {
                    assert_eq!(error["type"], "invalid_request_error");
                }
            }
        }
    }

    #[tokio::test]
    async fn model_turn_rejections_keep_codes_and_retry_hints() {
        use stravia_runtime_contract::model_turn::ModelTurnError;
        for (code, status) in [
            ("tool_namespace_collision", 400),
            ("sealed_agent_message_unsupported", 400),
            ("target_rpm_exceeded", 429),
            ("target_rpm_queue_full", 503),
            ("model_routing_hold", 503),
        ] {
            let mut error = ModelTurnError::new(code, "Failed");
            error.retry_after_secs = code.starts_with("target_rpm_").then_some(12);
            let response = crate::proxy::error_envelope::project(
                model_turn_error_response(error),
                Protocol::OpenResponses,
            );
            assert_eq!(response.status().as_u16(), status);
            if code.starts_with("target_rpm_") {
                assert_eq!(response.headers()[axum::http::header::RETRY_AFTER], "12");
            }
            let body: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(body["error"]["code"], code);
            if status == 400 {
                assert_eq!(body["error"]["type"], "invalid_request");
            }
        }
    }

    #[test]
    fn fingerprint_routing_hold_returns_service_unavailable() {
        let error = stravia_runtime_contract::model_turn::ModelTurnError::new(
            "model_routing_hold",
            "Paused",
        );
        assert_eq!(
            model_turn_error_response(error).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn upstream_metadata_prevents_platform_redaction_classification() {
        use stravia_runtime_contract::model_turn::ModelTurnError;
        for field in ["kind", "retry", "status"] {
            let mut error = ModelTurnError::new("redaction_storage_unavailable", "failed");
            match field {
                "kind" => {
                    error.upstream_error_kind = Some(
                        stravia_runtime_contract::protocol::ir::AiErrorKind::ServiceUnavailable,
                    )
                }
                "retry" => error.retry_after_secs = Some(7),
                _ => error.upstream_status = Some(503),
            }
            let response = model_turn_error_response(error);
            assert!(
                response
                    .extensions()
                    .get::<crate::model_turn::UpstreamErrorResponse>()
                    .is_some()
            );
            if field == "retry" {
                assert_eq!(response.headers()["retry-after"], "7");
            }
            let body: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(body["error"].get("retryable").is_none());
        }
    }

    #[tokio::test]
    async fn upstream_body_is_preserved_but_synthesized_errors_are_projected() {
        use crate::proxy::error_envelope::project;
        use stravia_runtime_contract::model_turn::ModelTurnError;
        let mut error = ModelTurnError::new("STRAVIA_UPSTREAM_ERROR", "failed");
        error.upstream_status = Some(502);
        let response = project(model_turn_error_response(error), Protocol::OpenResponses);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["error"]["code"], "invalid_upstream_response");

        let mut error = ModelTurnError::new("redaction_storage_unavailable", "failed");
        error.upstream_status = Some(503);
        error.upstream_body = Some(Box::new(serde_json::json!({"error":{"code":"remote"}})));
        let response = project(model_turn_error_response(error), Protocol::OpenResponses);
        assert!(
            response
                .extensions()
                .get::<crate::model_turn::UpstreamErrorResponse>()
                .is_some()
        );
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["error"]["code"], "remote");
    }

    #[tokio::test]
    async fn attachment_model_turn_storage_error_is_platform_500_without_internal_detail() {
        let secret = "attachment-model-turn-secret";
        let mut error = stravia_runtime_contract::model_turn::ModelTurnError::new(
            "attachment_ingest_failed",
            format!("Artifact storage failed: database_url=sqlite:///{secret}"),
        );
        error.upstream_status = Some(500);

        let response = model_turn_error_response(error);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            response
                .extensions()
                .get::<crate::model_turn::UpstreamErrorResponse>()
                .is_none()
        );
        let diagnostic = response
            .extensions()
            .get::<crate::interaction_observation::FailureDiagnostic>()
            .expect("platform diagnostic");
        assert_eq!(diagnostic.source.as_deref(), Some("platform"));
        assert!(
            diagnostic
                .message
                .as_deref()
                .unwrap()
                .contains("Artifact storage failed:")
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("attachment error body");
        assert!(!String::from_utf8_lossy(&body).contains(secret));
    }

    #[tokio::test]
    async fn redaction_errors_map_to_non_retryable_platform_statuses_never_502() {
        use stravia_runtime_contract::redaction::{RedactionError, outbound_restore_error};

        let cases = [
            (
                stravia_runtime_contract::model_turn::ModelTurnError::from(
                    RedactionError::InvalidText,
                ),
                StatusCode::UNPROCESSABLE_ENTITY,
                "redaction_invalid_text",
            ),
            (
                stravia_runtime_contract::model_turn::ModelTurnError::from(
                    RedactionError::AmbiguousToolResult,
                ),
                StatusCode::UNPROCESSABLE_ENTITY,
                "redaction_ambiguous_tool_result",
            ),
            (
                outbound_restore_error(RedactionError::InvalidText),
                StatusCode::INTERNAL_SERVER_ERROR,
                "reversible_redaction_failed",
            ),
            (
                stravia_runtime_contract::model_turn::ModelTurnError::from(
                    RedactionError::Detection,
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
                "redaction_engine_failed",
            ),
            (
                stravia_runtime_contract::model_turn::ModelTurnError::from(RedactionError::Storage),
                StatusCode::SERVICE_UNAVAILABLE,
                "redaction_storage_unavailable",
            ),
        ];

        for (error, expected_status, expected_code) in cases {
            assert_eq!(error.code, expected_code);
            let response = model_turn_error_response(error);
            assert_eq!(response.status(), expected_status);
            assert_ne!(response.status(), StatusCode::BAD_GATEWAY);
            assert!(
                response
                    .extensions()
                    .get::<crate::model_turn::UpstreamErrorResponse>()
                    .is_none(),
                "{expected_code} must not be classified as upstream error"
            );
            let diagnostic = response
                .extensions()
                .get::<crate::interaction_observation::FailureDiagnostic>()
                .expect("platform diagnostic");
            assert_eq!(diagnostic.source.as_deref(), Some("platform"));
            assert_eq!(diagnostic.code.as_deref(), Some(expected_code));
            assert_eq!(diagnostic.status_code, Some(expected_status.as_u16()));
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("redaction error body");
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["error"]["code"], expected_code);
            assert_eq!(json["error"]["retryable"], false);
        }
    }
}
