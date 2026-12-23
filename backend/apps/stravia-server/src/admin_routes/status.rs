use super::*;

// ── Status ──

pub(super) async fn get_status() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "running",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// 统一把类型化 CatalogError 映射为带 code/params 的 HTTP 响应,
/// 供 provider 创建、模型目录等管理面接口共用。
pub(super) fn catalog_error_response(error: &CatalogError) -> axum::response::Response {
    let (status, code, message, params) = match error {
        CatalogError::ScopeRefresh { provider_id, .. } => (
            StatusCode::BAD_GATEWAY,
            "CATALOG_SCOPE_REFRESH_FAILED",
            "Provider Catalog scope refresh failed. Provider Models were not changed; retry the operation.",
            serde_json::json!({ "provider_id": provider_id }),
        ),
        CatalogError::ModelNotFound { id } => (
            StatusCode::NOT_FOUND,
            "CATALOG_MODEL_NOT_FOUND",
            "Canonical Model was not found in the active catalog revision.",
            serde_json::json!({ "model_id": id }),
        ),
        CatalogError::ProviderNotFound { provider_id } => (
            StatusCode::NOT_FOUND,
            "CATALOG_PROVIDER_NOT_FOUND",
            "Catalog provider was not found in the active catalog revision.",
            serde_json::json!({ "provider_id": provider_id }),
        ),
        CatalogError::ChannelNotFound {
            provider_id,
            channel_id,
        } => (
            StatusCode::NOT_FOUND,
            "CATALOG_CHANNEL_NOT_FOUND",
            "Catalog channel was not found in the active catalog revision.",
            serde_json::json!({ "provider_id": provider_id, "channel_id": channel_id }),
        ),
        CatalogError::ChannelChanged {
            provider_id,
            channel_id,
        } => (
            StatusCode::CONFLICT,
            "CATALOG_FINGERPRINT_STALE",
            "The selected Catalog channel changed. Refresh and select it again.",
            serde_json::json!({ "provider_id": provider_id, "channel_id": channel_id }),
        ),
    };
    (
        status,
        Json(serde_json::json!({
            "code": code,
            "error": message,
            "params": params,
        })),
    )
        .into_response()
}

pub(super) fn resource_in_use_response(
    error: &stravia_core::ResourceInUseError,
) -> axum::response::Response {
    (
        StatusCode::CONFLICT,
        Json(serde_json::json!({
            "code": stravia_core::ResourceInUseError::CODE,
            "error": error.to_string(),
            "params": {
                "blockers": error.blockers,
            },
        })),
    )
        .into_response()
}

pub(super) fn provider_model_err(error: anyhow::Error) -> axum::response::Response {
    if error.is::<stravia_admin::OperationCommitted>() || stravia_admin::is_storage_error(&error) {
        return err(error);
    }
    if let Some(in_use) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<stravia_core::ResourceInUseError>())
    {
        return resource_in_use_response(in_use);
    }
    if let Some(catalog_error) = error.downcast_ref::<CatalogError>() {
        return catalog_error_response(catalog_error);
    }
    let message = error.to_string();
    let failure = error
        .downcast_ref::<ProviderModelSyncFailure>()
        .or_else(|| {
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<ProviderModelSyncFailure>())
        });
    let structured_message = error
        .chain()
        .find_map(|cause| serde_json::from_str::<serde_json::Value>(&cause.to_string()).ok());
    if let Some(value) = structured_message
        && let Some(code) = value.get("code").and_then(serde_json::Value::as_str)
    {
        let status = match code {
            "PROVIDER_MODEL_NOT_FOUND" => StatusCode::NOT_FOUND,
            "PROVIDER_MODEL_CONFLICT" | "PROVIDER_MODEL_SOURCE_UNAVAILABLE" => StatusCode::CONFLICT,
            _ => StatusCode::BAD_REQUEST,
        };
        let body = serde_json::json!({
            "code": code,
            "error": value.get("message").and_then(serde_json::Value::as_str)
                .unwrap_or("Provider Model request failed"),
            "params": value.get("params").cloned().unwrap_or(serde_json::Value::Null),
        });
        return (status, Json(body)).into_response();
    }
    let body = serde_json::json!({ "error": message });
    let status = if failure.is_some_and(|failure| {
        failure.summary.error.as_deref().is_some_and(|message| {
            message.starts_with("Provider or model changed during discovery;")
        })
    }) {
        StatusCode::CONFLICT
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, Json(body)).into_response()
}

pub(super) fn err(e: anyhow::Error) -> axum::response::Response {
    let project = e.is::<stravia_admin::ProjectCommitted>();
    if project || e.is::<stravia_admin::OperationCommitted>() {
        tracing::warn!(project, "change committed before follow-up failure");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(stravia_api_contract::ErrorEnvelope {
                code: if e.is::<stravia_admin::ProviderAllowanceRefreshFailed>() {
                    "PROVIDER_ALLOWANCE_REFRESH_FAILED"
                } else if e.is::<stravia_admin::BatchBindRefreshFailed>() {
                    "BATCH_BIND_REFRESH_FAILED"
                } else if project {
                    "PROJECT_COMMITTED"
                } else {
                    "OPERATION_COMMITTED"
                }
                .into(),
                message: if project {
                    stravia_admin::ProjectCommitted.to_string()
                } else {
                    stravia_admin::OperationCommitted.to_string()
                },
                field: None,
                params: None,
                blockers: None,
                commit_state: stravia_api_contract::CommitState::Committed,
                retryable: false,
            }),
        )
            .into_response();
    }
    if let Some(denied) = e.downcast_ref::<stravia_admin::identity::AuthorizationDenied>() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": {"code": denied.code, "message": denied.message}})),
        )
            .into_response();
    }
    if let Some(in_use) = e
        .chain()
        .find_map(|cause| cause.downcast_ref::<stravia_core::ResourceInUseError>())
    {
        return resource_in_use_response(in_use);
    }
    if let Some(catalog_error) = e.downcast_ref::<CatalogError>() {
        return catalog_error_response(catalog_error);
    }
    // 存储错误的上下文可能含路径、连接信息或业务数据，不能向客户端转发。
    if stravia_admin::is_storage_error(&e)
        || matches!(
            e.downcast_ref::<stravia_worker::WorkerDispatchError>(),
            Some(stravia_worker::WorkerDispatchError::Storage(_))
        )
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "code": "STORAGE_ERROR", "error": "Storage operation failed." })),
        )
            .into_response();
    }
    let message = e.to_string();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&message)
        && let Some(code) = value.get("code").and_then(serde_json::Value::as_str)
    {
        let status = if code.ends_with("_NOT_FOUND") {
            StatusCode::NOT_FOUND
        } else if code.ends_with("_CONFLICT")
            || code.ends_with("_BOUND")
            || code.ends_with("_UNAVAILABLE")
        {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_REQUEST
        };
        return (
            status,
            Json(serde_json::json!({
                "code": code,
                "error": value
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&message),
                "params": value.get("params").cloned().unwrap_or(serde_json::Value::Null),
            })),
        )
            .into_response();
    }
    let lower = message.to_ascii_lowercase();
    let status = if lower.contains("not found") {
        StatusCode::NOT_FOUND
    } else if lower.contains("already exists") || lower.contains("conflict") {
        StatusCode::CONFLICT
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

pub(super) fn oauth_err(e: anyhow::Error) -> axum::response::Response {
    err(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn post_write_failures_never_invite_replay() -> anyhow::Result<()> {
        for (error, code) in [
            (
                anyhow::anyhow!("private hook failure").context(stravia_admin::OperationCommitted),
                "OPERATION_COMMITTED",
            ),
            (
                anyhow::anyhow!("private follow-up failure")
                    .context(stravia_admin::ProjectCommitted),
                "PROJECT_COMMITTED",
            ),
        ] {
            let response = err(error);
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(
                body.get("code").and_then(serde_json::Value::as_str),
                Some(code)
            );
            assert_eq!(
                body.get("commit_state").and_then(serde_json::Value::as_str),
                Some("committed")
            );
            assert_eq!(
                body.get("retryable").and_then(serde_json::Value::as_bool),
                Some(false)
            );
            assert!(!body.to_string().contains("private"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn provider_model_committed_wins_over_storage_and_domain_errors() -> anyhow::Result<()> {
        for error in [
            anyhow::Error::new(std::io::Error::other("storage")),
            anyhow::anyhow!("cache"),
        ] {
            let response = provider_model_err(error.context(stravia_admin::OperationCommitted));
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
            assert_eq!(body["commit_state"], "committed");
            assert_eq!(body["retryable"], false);
        }
        Ok(())
    }

    #[tokio::test]
    async fn batch_bind_io_failure_takes_precedence_over_not_found_context() -> anyhow::Result<()> {
        let response = err(anyhow::Error::new(std::io::Error::other("offline"))
            .context("provider not found: failed read"));
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = to_bytes(response.into_body(), usize::MAX).await?;
        let body: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert!(body["params"]["item_index"].is_null());
        assert_eq!(body["code"], "STORAGE_ERROR");
        assert_eq!(body["error"], "Storage operation failed.");
        Ok(())
    }

    #[tokio::test]
    async fn resource_in_use_error_maps_to_409_structured_json() -> anyhow::Result<()> {
        let blocker = stravia_core::ResourceBlocker {
            kind: "route".to_owned(),
            id: "route-1".to_owned(),
            label: "gpt-local".to_owned(),
            detail: Some("worker_engine=llama.cpp".to_owned()),
        };
        let in_use = stravia_core::ResourceInUseError::new(
            "worker is still referenced",
            vec![blocker.clone()],
        );
        let wrapped = anyhow::Error::new(in_use).context("failed to delete worker");

        for response in [
            err(wrapped),
            provider_model_err(anyhow::Error::new(stravia_core::ResourceInUseError::new(
                "worker is still referenced",
                vec![blocker],
            ))),
        ] {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let bytes = to_bytes(response.into_body(), usize::MAX).await?;
            let json: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert_eq!(json["code"], "resource_in_use");
            assert_eq!(json["error"], "worker is still referenced");
            assert_eq!(json["params"]["blockers"][0]["kind"], "route");
            assert_eq!(json["params"]["blockers"][0]["id"], "route-1");
            assert_eq!(json["params"]["blockers"][0]["label"], "gpt-local");
            assert_eq!(
                json["params"]["blockers"][0]["detail"],
                "worker_engine=llama.cpp"
            );
        }
        Ok(())
    }
}
