use super::*;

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

pub(super) fn coded_error_response(status: StatusCode, code: &str, message: &str) -> Response {
    coded_error_response_with_diagnostic(status, code, message, message)
}

fn coded_error_response_with_diagnostic(
    status: StatusCode,
    code: &str,
    public_message: &str,
    diagnostic_message: &str,
) -> Response {
    let mut response = (
        status,
        axum::Json(serde_json::json!({
            "error": {
                "code": code,
                "message": public_message,
            }
        })),
    )
        .into_response();
    response
        .extensions_mut()
        .insert(crate::interaction_observation::FailureDiagnostic::platform(
            code,
            diagnostic_message,
            status.as_u16(),
        ));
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
        } => error.render(None),
        GatewayError::Unauthorized { .. } => error_response(401, "invalid api key"),
        GatewayError::Forbidden {
            reason: AccessDenial::ModelNotAllowed,
        } => error_response(403, "api key not allowed for this model"),
        _ => error.render(None),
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
    err.render(None)
}

pub(crate) fn hook_failure_response(error: impl std::fmt::Display) -> Response {
    tracing::error!(error = %error, "inference hook failed");
    let mut response = error_response(500, "hook_failed");
    response
        .extensions_mut()
        .insert(crate::interaction_observation::FailureDiagnostic::platform(
            "hook_failed",
            error.to_string(),
            500,
        ));
    response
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
    match error.code.as_str() {
        "cancelled" => StatusCode::from_u16(499).expect("valid cancellation status"),
        "deadline_exceeded" => StatusCode::GATEWAY_TIMEOUT,
        "model_not_found" | "STRAVIA_NOT_FOUND" => StatusCode::NOT_FOUND,
        "model_unavailable"
        | "provider_unavailable"
        | "target_ineligible"
        | "model_routing_hold" => StatusCode::SERVICE_UNAVAILABLE,
        "target_rpm_exceeded" | "allowance_suspended" => StatusCode::TOO_MANY_REQUESTS,
        "target_rpm_queue_full" => StatusCode::SERVICE_UNAVAILABLE,
        "input_modality_unsupported"
        | "native_image_generation_unsupported"
        | "compaction_unsupported"
        | "compaction_target_mismatch"
        | "invalid_compaction_state"
        | "vendor_request_invalid"
        | "upstream_invalid_request"
        | "compaction_conflict"
        | "tool_namespace_collision"
        | "invalid_request" => StatusCode::BAD_REQUEST,
        "protocol_lossy_rejected" | "STRAVIA_PROTOCOL_LOSSY_REJECTED" => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        "api_key_model_forbidden" | "capability_forbidden" | "STRAVIA_FORBIDDEN" => {
            StatusCode::FORBIDDEN
        }
        "STRAVIA_AUTH_ERROR" => StatusCode::UNAUTHORIZED,
        code => stravia_runtime_contract::redaction::redaction_error_classification(code)
            .and_then(|(_, status)| StatusCode::from_u16(status).ok())
            .unwrap_or(StatusCode::BAD_GATEWAY),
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
    if matches!(
        error.code.as_str(),
        "target_rpm_exceeded" | "target_rpm_queue_full"
    ) {
        let mut response = coded_error_response(status, &error.code, &error.message);
        if let Some(seconds) = error.retry_after_secs {
            response.headers_mut().insert(
                reqwest::header::RETRY_AFTER,
                reqwest::header::HeaderValue::from_str(&seconds.to_string())
                    .expect("valid seconds"),
            );
        }
        return response;
    }
    if let Some(body) = error.upstream_body {
        let mut response = (status, axum::Json(body)).into_response();
        response
            .extensions_mut()
            .insert(crate::model_turn::UpstreamErrorResponse);
        return response;
    }
    if stravia_runtime_contract::redaction::canonical_redaction_error_code(&error.code).is_some() {
        let mut response = (
            status,
            axum::Json(serde_json::json!({
                "error": {
                    "code": error.code,
                    "message": error.message,
                    "retryable": false,
                }
            })),
        )
            .into_response();
        response.extensions_mut().insert(
            crate::interaction_observation::FailureDiagnostic::platform(
                error.code,
                error.message,
                status.as_u16(),
            ),
        );
        return response;
    }
    if error.code == "attachment_ingest_failed" {
        let public_message = model_turn_public_message(&error, status);
        return coded_error_response_with_diagnostic(
            status,
            &error.code,
            public_message,
            &error.message,
        );
    }
    if let Some(status) = error
        .upstream_status
        .and_then(|status| StatusCode::from_u16(status).ok())
    {
        let mut response = coded_error_response(status, &error.code, &error.message);
        response
            .extensions_mut()
            .insert(crate::model_turn::UpstreamErrorResponse);
        return response;
    }
    if error.code.starts_with("STRAVIA_") {
        let message = model_turn_public_message(&error, status).to_owned();
        let code = error.code;
        let mut response = (
            status,
            axum::Json(serde_json::json!({
                "error": {
                    "type": code,
                    "code": status.as_u16(),
                    "message": message,
                }
            })),
        )
            .into_response();
        // 运行收口按稳定错误码集合区分错误的请求（模型不存在、无权使用模型）；
        // 本分支此前不落诊断，导致这些 Run 永远无法归类。
        response.extensions_mut().insert(
            crate::interaction_observation::FailureDiagnostic::platform(
                code,
                message.clone(),
                status.as_u16(),
            ),
        );
        response
    } else {
        coded_error_response(status, &error.code, &error.message)
    }
}

pub(super) fn model_turn_execute_failure(
    ctx: &RequestContext,
    error: stravia_runtime_contract::model_turn::ModelTurnError,
) -> Response {
    if let Some(rejection) = ctx
        .extensions
        .get::<Arc<InferenceAdmission>>()
        .and_then(|admission| admission.rejection())
    {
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
