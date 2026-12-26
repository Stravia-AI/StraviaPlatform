use anyhow::Context;

use crate::db::models::{RouteConfig, RoutePurpose, TargetConfig, TargetConfigMode};

#[derive(sqlx::FromRow)]
pub(in crate::storage) struct TextTargetRow {
    worker_engine_id: Option<String>,
    capabilities: Option<sqlx::types::Json<stravia_worker_contract::ModelCapabilityMetadata>>,
}

impl TextTargetRow {
    pub(in crate::storage) fn model(
        &self,
    ) -> Option<(&str, &stravia_worker_contract::ModelCapabilityMetadata)> {
        Some((
            self.worker_engine_id.as_deref()?,
            &self.capabilities.as_ref()?.0,
        ))
    }
}

#[derive(sqlx::FromRow)]
pub(in crate::storage) struct RouteRow {
    id: String,
    model_id: String,
    display_name: Option<String>,
    purpose: Option<RoutePurpose>,
    default_thinking_level: Option<String>,
    billing_json: Option<sqlx::types::Json<crate::pricing::BillingConfig>>,
    balance: String,
    is_enabled: bool,
    created_at: String,
}

impl RouteRow {
    pub(in crate::storage) fn into_route(self) -> RouteConfig {
        RouteConfig {
            id: self.id.into(),
            model_id: self.model_id.into(),
            display_name: self.display_name,
            purpose: self.purpose,
            web_search_bound: false,
            default_thinking_level: self.default_thinking_level,
            billing: self.billing_json.map(|billing| billing.0),
            balance: self.balance,
            is_enabled: self.is_enabled,
            created_at: self.created_at,
            supported_thinking_levels: Vec::new(),
            max_output_tokens: None,
            context_window: None,
            supports_image_input: false,
            supports_remote_compaction: false,
            targets: Vec::new(),
        }
    }
}

#[derive(sqlx::FromRow)]
pub(in crate::storage) struct TargetRow {
    pub(in crate::storage) id: String,
    pub(in crate::storage) model_id: String,
    backend_kind: String,
    provider_id: Option<String>,
    worker_id: Option<String>,
    worker_engine_id: Option<String>,
    model: String,
    enabled: bool,
    priority: i32,
    first_token_timeout_ms: i64,
    target_retry_budget: i32,
    target_cooldown_ms: i64,
    config_mode: TargetConfigMode,
    created_at: String,
    thinking_level_map: sqlx::types::Json<Vec<crate::thinking::ThinkingLevelMapping>>,
    max_queue_wait_ms: Option<i64>,
}

impl TargetRow {
    pub(in crate::storage) fn destination(
        &self,
    ) -> anyhow::Result<crate::db::identity::TargetDestination> {
        match self.backend_kind.as_str() {
            "provider" => {
                let provider_id = self
                    .provider_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .context("provider target missing provider_id")?;
                Ok(crate::db::identity::TargetDestination::new(
                    provider_id.into(),
                    self.model.as_str().into(),
                ))
            }
            "worker" => {
                let worker_id = self
                    .worker_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .context("worker target missing worker_id")?;
                let engine_id = self
                    .worker_engine_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .context("worker target missing worker_engine_id")?;
                Ok(crate::db::identity::TargetDestination::worker(
                    worker_id.into(),
                    engine_id.into(),
                    self.model.as_str().into(),
                ))
            }
            other => anyhow::bail!("unknown target backend_kind: {other}"),
        }
    }

    pub(in crate::storage) fn try_into_target(self) -> anyhow::Result<TargetConfig> {
        let destination = self.destination()?;
        let max_queue_wait_ms = self
            .max_queue_wait_ms
            .map(|value| u64::try_from(value).context("negative max_queue_wait_ms"))
            .transpose()?;
        Ok(TargetConfig {
            id: self.id.into(),
            model_id: self.model_id.into(),
            destination,
            enabled: self.enabled,
            priority: self.priority,
            first_token_timeout_ms: self.first_token_timeout_ms,
            target_retry_budget: self.target_retry_budget,
            target_cooldown_ms: self.target_cooldown_ms,
            max_queue_wait_ms,
            config_mode: self.config_mode,
            created_at: self.created_at,
            thinking_level_map: self.thinking_level_map.0,
            model_name: None,
            purpose_mismatch: false,
            route_purposes: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::RoutePurpose;
    use crate::db::models::{CreateTarget, PutRoute};
    use crate::storage::{
        MemoryStorage, PostgresStorage, RouteSpaceMismatch, SqliteStorage, Storage,
    };
    use stravia_worker::{CreateManagedSidecarWorker, ReportedWorkerModel};
    use stravia_worker_contract::{
        ENGINE_ID_LLAMA_CPP, ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind,
    };

    async fn verify_drifted_route_stop(storage: &dyn Storage) -> anyhow::Result<()> {
        let worker = storage
            .workers()
            .get_or_create_managed_sidecar(CreateManagedSidecarWorker::default())
            .await?;
        let model = |name: &str, space: &str| ReportedWorkerModel {
            engine_id: ENGINE_ID_LLAMA_CPP.into(),
            model_id: name.into(),
            install_state: ModelInstallState::Ready,
            capabilities: ModelCapabilityMetadata {
                supported_purposes: vec![ModelPurposeKind::Rerank],
                extra: Some(serde_json::json!({
                    "space_id": space, "score_kind": "logit", "pooling": "rank", "max_input_tokens": 512
                })),
                ..Default::default()
            },
            source: None,
            disk_bytes: 1024,
            last_reported_at: 1000,
        };
        let target = |name: &str| CreateTarget::worker(&worker.id, ENGINE_ID_LLAMA_CPP, name);
        let store = storage.routes();
        let mut update = PutRoute {
            id: None,
            model_id: "rank".into(),
            display_name: None,
            purpose: Some(RoutePurpose::Rerank),
            selection_strategy: "traffic_equalization".into(),
            is_enabled: false,
            targets: Some(vec![target("primary"), target("replica")]),
            default_thinking_level: None,
            billing: None,
        };
        let mixed = [model("primary", "other"), model("replica", "original")];
        storage
            .workers()
            .sync_worker_models(&worker.id, &mixed, 1000)
            .await?;
        assert!(
            store
                .put(update.clone())
                .await
                .unwrap_err()
                .is::<RouteSpaceMismatch>()
        );
        let same = [model("primary", "original"), model("replica", "original")];
        storage
            .workers()
            .sync_worker_models(&worker.id, &same, 1001)
            .await?;
        let route = store.put(update.clone()).await?;
        assert_eq!(
            store.text_space_id(&route.id).await?.as_deref(),
            Some("original")
        );
        update.id = Some(route.id.clone());
        update.targets = None;
        update.is_enabled = true;
        assert!(store.put(update.clone()).await?.is_enabled);
        storage
            .workers()
            .sync_worker_models(&worker.id, &mixed, 1002)
            .await?;
        update.is_enabled = false;
        let stopped = store.put(update.clone()).await?;
        assert!(!stopped.is_enabled);
        assert_eq!(stopped.targets.len(), 2);
        for invalid in [
            PutRoute {
                is_enabled: true,
                ..update.clone()
            },
            PutRoute {
                targets: Some(vec![target("primary")]),
                ..update.clone()
            },
            PutRoute {
                purpose: Some(RoutePurpose::Embedding),
                ..update.clone()
            },
        ] {
            assert!(
                store
                    .put(invalid)
                    .await
                    .unwrap_err()
                    .is::<RouteSpaceMismatch>()
            );
        }
        let saved = store.get("rank").await?.unwrap();
        assert!(!saved.is_enabled);
        assert_eq!(saved.purpose, Some(RoutePurpose::Rerank));
        assert_eq!(saved.targets.len(), 2);
        assert_eq!(
            store.text_space_id(&route.id).await?.as_deref(),
            Some("original")
        );
        update.targets = Some(vec![target("replica")]);
        assert!(!store.put(update.clone()).await?.is_enabled);
        update.targets = None;
        update.is_enabled = true;
        assert!(store.put(update).await?.is_enabled);
        Ok(())
    }

    #[tokio::test]
    async fn memory_drifted_text_route_can_stop_before_repair() -> anyhow::Result<()> {
        verify_drifted_route_stop(&MemoryStorage::new(vec![], vec![], vec![])).await
    }

    #[tokio::test]
    async fn sqlite_drifted_text_route_can_stop_before_repair() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let pool = crate::test_support::migrated_sqlite_file_pool(dir.path()).await?;
        verify_drifted_route_stop(&SqliteStorage::from_pool(pool)).await
    }

    #[tokio::test]
    async fn postgres_drifted_text_route_can_stop_before_repair() -> anyhow::Result<()> {
        let Some(url) = std::env::var("DB_URL")
            .ok()
            .or_else(|| std::env::var("STRAVIA_TEST_POSTGRES_URL").ok())
            .or_else(|| std::env::var("DATABASE_URL").ok())
        else {
            return Ok(());
        };
        let isolated = crate::test_support::IsolatedPostgresSchema::connect_latest(
            &url,
            "stravia_route_stop",
            10,
        )
        .await?;
        let result =
            verify_drifted_route_stop(&PostgresStorage::from_pool(isolated.pool.clone())).await;
        isolated.close().await?;
        result
    }
}
