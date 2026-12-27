use super::*;
use crate::operations::{ServerFailure, reject, reject_with};
use stravia_admin::{AdminError, AdminErrorKind};
use stravia_api_contract::CommitState;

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
    reject_with(status, code, message, params)
}

fn resource_in_use_response(error: &stravia_core::ResourceInUseError) -> axum::response::Response {
    reject_with(
        StatusCode::CONFLICT,
        error.code(),
        &error.to_string(),
        serde_json::json!({"blockers":error.blockers}),
    )
}

pub(super) fn provider_model_err(error: anyhow::Error) -> axum::response::Response {
    admin_failure(error, true)
}

pub(super) fn err(error: anyhow::Error) -> axum::response::Response {
    admin_failure(error, false)
}

fn admin_failure(e: anyhow::Error, provider_model: bool) -> axum::response::Response {
    let project = e.is::<stravia_admin::ProjectCommitted>();
    if project || e.is::<stravia_admin::OperationCommitted>() {
        tracing::warn!(project, "change committed before follow-up failure");
        let code = if e.is::<stravia_admin::ProviderAllowanceRefreshFailed>() {
            "PROVIDER_ALLOWANCE_REFRESH_FAILED"
        } else if e.is::<stravia_admin::BatchBindRefreshFailed>() {
            "BATCH_BIND_REFRESH_FAILED"
        } else if project {
            "PROJECT_COMMITTED"
        } else {
            "OPERATION_COMMITTED"
        };
        return ServerFailure::new(code)
            .with_state(CommitState::Committed)
            .response(StatusCode::INTERNAL_SERVER_ERROR);
    }
    if let Some(denied) = e.downcast_ref::<stravia_admin::identity::AuthorizationDenied>() {
        return reject(StatusCode::FORBIDDEN, &denied.code, &denied.message);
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
        return ServerFailure::new("STORAGE_ERROR").response(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let domain = e.downcast_ref::<AdminError>();
    let kind = match domain {
        // 模型接口只对显式模型错误及同步 CAS 失败区分 404/409。
        Some(error)
            if provider_model && error.code.is_none() && !e.is::<ProviderModelSyncFailure>() =>
        {
            AdminErrorKind::Invalid
        }
        Some(error) => error.kind,
        None => AdminErrorKind::Invalid,
    };
    let status = match kind {
        AdminErrorKind::Invalid => StatusCode::BAD_REQUEST,
        AdminErrorKind::NotFound => StatusCode::NOT_FOUND,
        AdminErrorKind::Conflict => StatusCode::CONFLICT,
    };
    if let Some(error) = domain
        && let Some(code) = error.code
    {
        return reject_with(status, code, &error.message, error.params.clone());
    }
    crate::operations::http_failure(status, &e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn diagnostics_cannot_choose_status_or_error_code() -> anyhow::Result<()> {
        for diagnostic in [
            "conflict",
            "not found",
            "already exists",
            r#"{"code":"FAKE_NOT_FOUND","message":"fake"}"#,
        ] {
            let response = err(anyhow::anyhow!(diagnostic));
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
            assert_eq!(body["code"], "HTTP_400");
        }
        Ok(())
    }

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
        assert_eq!(body["message"], "Storage operation failed.");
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
            assert_eq!(json["message"], "worker is still referenced");
            assert_eq!(json["blockers"][0]["kind"], "route");
            assert_eq!(json["blockers"][0]["id"], "route-1");
            assert_eq!(json["blockers"][0]["label"], "gpt-local");
            assert_eq!(json["blockers"][0]["detail"], "worker_engine=llama.cpp");
        }
        Ok(())
    }
}
