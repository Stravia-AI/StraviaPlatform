use crate::db::models::{CreateWebProvider, UpdateWebProvider, WebAccessSettings, WebProvider};
use crate::storage::traits::WebProviderConflict;
use crate::storage::traits::{
    ProviderTestResult, WebAccessApiKeyPermissions, WebAccessRuntimeConfig, WebProviderStore,
    validate_web_access_provider_lists,
};
use anyhow::Context;
use async_trait::async_trait;
use sqlx::{Pool, Postgres, types::Json};

const SEARCH_IDS_KEY: &str = "web_access_search_provider_ids";
const FETCH_IDS_KEY: &str = "web_access_fetch_provider_ids";
const FETCH_PROXY_MODE_KEY: &str = "web_access_fetch_proxy_mode";
const SELECT_WEB_PROVIDER: &str = "SELECT id, name, kind, api_key, proxy_mode, config_json, last_test_success, to_char(last_test_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS last_test_at, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at, to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at FROM web_providers";

#[derive(Clone)]
pub(super) struct PostgresWebProviderStore {
    pub(super) pool: Pool<Postgres>,
}

#[async_trait]
impl WebProviderStore for PostgresWebProviderStore {
    async fn list(&self) -> anyhow::Result<Vec<WebProvider>> {
        Ok(
            sqlx::query_as::<_, WebProvider>(sqlx::AssertSqlSafe(format!(
                "{SELECT_WEB_PROVIDER} ORDER BY created_at DESC"
            )))
            .fetch_all(&self.pool)
            .await?,
        )
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<WebProvider>> {
        Ok(
            sqlx::query_as::<_, WebProvider>(sqlx::AssertSqlSafe(format!(
                "{SELECT_WEB_PROVIDER} WHERE id = $1"
            )))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?,
        )
    }

    async fn create_with_policy(
        &self,
        input: CreateWebProvider,
        singleton: bool,
    ) -> anyhow::Result<WebProvider> {
        let id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::WPRV,
        );
        let mut tx = self.pool.begin().await?;
        // 与重命名共用写锁，避免不同实例同时通过大小写不敏感的唯一性检查。
        sqlx::query("LOCK TABLE web_providers IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        if singleton
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM web_providers WHERE kind=$1)",
            )
            .bind(&input.kind)
            .fetch_one(&mut *tx)
            .await?
        {
            return Err(WebProviderConflict::Singleton.into());
        }
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM web_providers WHERE lower(trim(name))=lower(trim($1)))",
        )
        .bind(&input.name)
        .fetch_one(&mut *tx)
        .await?
        {
            return Err(WebProviderConflict::Name.into());
        }
        sqlx::query(
            "INSERT INTO web_providers (id, name, kind, api_key, proxy_mode, config_json)
     VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&id)
        .bind(input.name.trim())
        .bind(input.kind)
        .bind(input.api_key)
        .bind(input.proxy_mode)
        .bind(input.config.map(Json))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get(&id)
            .await
            .context(crate::admin_seam::OperationCommitted)?
            .context(crate::admin_seam::OperationCommitted)
    }

    async fn update(&self, id: &str, input: UpdateWebProvider) -> anyhow::Result<WebProvider> {
        let mut tx = self.pool.begin().await?;
        // 与重命名共用写锁，避免不同实例同时通过大小写不敏感的唯一性检查。
        sqlx::query("LOCK TABLE web_providers IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        let current = sqlx::query_as::<_, WebProvider>(sqlx::AssertSqlSafe(format!(
            "{SELECT_WEB_PROVIDER} WHERE id = $1 FOR UPDATE"
        )))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .context("Web Provider not found for update")?;
        let name = input.name.unwrap_or(current.name);
        if sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM web_providers WHERE lower(trim(name))=lower(trim($1)) AND id!=$2)").bind(&name).bind(id).fetch_one(&mut *tx).await? {return Err(WebProviderConflict::Name.into())}
        let api_key = match input.api_key {
            Some(value) => value,
            None => current.api_key,
        };
        let proxy_mode = input.proxy_mode.unwrap_or(current.proxy_mode);
        let config_json = match input.config {
            Some(value) => value.map(Json),
            None => current.config_json,
        };
        sqlx::query(
            "UPDATE web_providers
     SET name = $1, api_key = $2, proxy_mode = $3, config_json = $4,
         updated_at = CURRENT_TIMESTAMP
     WHERE id = $5",
        )
        .bind(name.trim())
        .bind(api_key)
        .bind(proxy_mode)
        .bind(config_json)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get(id)
            .await
            .context(crate::admin_seam::OperationCommitted)?
            .context(crate::admin_seam::OperationCommitted)
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM web_providers WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        for key in [SEARCH_IDS_KEY, FETCH_IDS_KEY] {
            sqlx::query(
                "UPDATE settings AS s
         SET value = (
             SELECT COALESCE(
                 jsonb_agg(entry.value ORDER BY entry.ordinality),
                 '[]'::jsonb
             )::text
             FROM jsonb_array_elements_text(s.value::jsonb)
                 WITH ORDINALITY AS entry(value, ordinality)
             WHERE entry.value <> $2
         ),
         updated_at = CURRENT_TIMESTAMP
         WHERE s.name = $1",
            )
            .bind(key)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn record_test_result(
        &self,
        provider_id: &str,
        result: ProviderTestResult,
    ) -> anyhow::Result<()> {
        let _ = result.tested_at;
        let updated=sqlx::query(
    "UPDATE web_providers SET last_test_success = $1, last_test_at = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP WHERE id = $2",
            )
            .bind(result.success)
            .bind(provider_id)
            .execute(&self.pool)
            .await?;
        anyhow::ensure!(
            updated.rows_affected() == 1,
            "Web provider removed during test"
        );
        Ok(())
    }
    async fn load_settings(&self) -> anyhow::Result<WebAccessSettings> {
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT name, value FROM settings WHERE name IN ($1, $2, $3)",
        )
        .bind(SEARCH_IDS_KEY)
        .bind(FETCH_IDS_KEY)
        .bind(FETCH_PROXY_MODE_KEY)
        .fetch_all(&self.pool)
        .await?;
        let values = rows
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>();
        Ok(WebAccessSettings {
            search_provider_ids: parse_ids(values.get(SEARCH_IDS_KEY)),
            fetch_provider_ids: parse_ids(values.get(FETCH_IDS_KEY)),
            fetch_proxy_mode: parse_proxy_mode(values.get(FETCH_PROXY_MODE_KEY)),
        })
    }

    async fn load_runtime_config(
        &self,
        api_key_id: &str,
    ) -> anyhow::Result<WebAccessRuntimeConfig> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT name, value FROM settings WHERE name IN ($1, $2, $3)",
        )
        .bind(SEARCH_IDS_KEY)
        .bind(FETCH_IDS_KEY)
        .bind(FETCH_PROXY_MODE_KEY)
        .fetch_all(&mut *tx)
        .await?;
        let web_providers = sqlx::query_as::<_, WebProvider>(sqlx::AssertSqlSafe(format!(
            "{SELECT_WEB_PROVIDER} ORDER BY created_at DESC"
        )))
        .fetch_all(&mut *tx)
        .await?;
        let api_key_permissions =
            sqlx::query_scalar::<_, bool>("SELECT is_enabled FROM api_keys WHERE id = $1")
                .bind(api_key_id)
                .fetch_optional(&mut *tx)
                .await?
                .map(|api_key_enabled| WebAccessApiKeyPermissions { api_key_enabled })
                .unwrap_or_default();
        tx.commit().await?;

        let values = rows
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>();
        let settings = WebAccessSettings {
            search_provider_ids: parse_ids(values.get(SEARCH_IDS_KEY)),
            fetch_provider_ids: parse_ids(values.get(FETCH_IDS_KEY)),
            fetch_proxy_mode: parse_proxy_mode(values.get(FETCH_PROXY_MODE_KEY)),
        };
        Ok(WebAccessRuntimeConfig {
            settings,
            web_providers,
            api_key_permissions,
        })
    }

    async fn save_settings(&self, settings: &WebAccessSettings) -> anyhow::Result<()> {
        let fetch_proxy_mode =
            crate::outbound_proxy::ProxySelection::parse(&settings.fetch_proxy_mode)?
                .as_str()
                .to_owned();
        let mut tx = self.pool.begin().await?;
        let providers = sqlx::query_as::<_, WebProvider>(sqlx::AssertSqlSafe(format!(
            "{SELECT_WEB_PROVIDER} FOR UPDATE"
        )))
        .fetch_all(&mut *tx)
        .await?;
        validate_web_access_provider_lists(&providers, settings)?;
        for (key, value) in [
            (
                SEARCH_IDS_KEY,
                serde_json::to_string(&settings.search_provider_ids)?,
            ),
            (
                FETCH_IDS_KEY,
                serde_json::to_string(&settings.fetch_provider_ids)?,
            ),
            (FETCH_PROXY_MODE_KEY, fetch_proxy_mode),
        ] {
            sqlx::query(
                "INSERT INTO settings (name, value) VALUES ($1, $2) ON CONFLICT(name) DO UPDATE SET value = EXCLUDED.value, updated_at = CURRENT_TIMESTAMP",
            )
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

fn parse_ids(value: Option<&String>) -> Vec<String> {
    value
        .and_then(|value| serde_json::from_str::<Vec<String>>(value).ok())
        .unwrap_or_default()
}

fn parse_proxy_mode(value: Option<&String>) -> String {
    value
        .map(String::as_str)
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(crate::outbound_proxy::default_proxy_mode)
}
