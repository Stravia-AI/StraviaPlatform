use std::collections::HashMap;

use crate::db::models::{CreateProject, Project, ProjectWithBindings, UpdateProject};
use crate::storage::money::parse_spend_limit;
use crate::storage::traits::{ProjectSpend, ProjectStore};

use super::*;

#[derive(Clone)]
pub(super) struct SqliteProjectStore {
    pub(super) pool: SqlitePool,
}

#[async_trait]
impl ProjectStore for SqliteProjectStore {
    async fn list(&self) -> anyhow::Result<Vec<ProjectWithBindings>> {
        let rows = sqlx::query_as::<_, Project>(
            "SELECT id, name, description, icon, is_default, is_enabled, expires_at, rpm_limit, spend_limit_nanos, allow_all_models, feature_overrides_json, created_at, updated_at FROM projects ORDER BY is_default DESC, created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut model_ids = load_all_project_model_ids(&self.pool).await?;
        let mut spends = load_all_project_spends(&self.pool).await?;
        let mut key_counts = load_all_project_api_key_counts(&self.pool).await?;

        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let project_model_ids = model_ids.remove(&row.id).unwrap_or_default();
            let spend = spends.remove(&row.id).unwrap_or_default();
            let api_key_count = key_counts.remove(&row.id).unwrap_or(0);
            items.push(project_with_bindings(
                row,
                project_model_ids,
                spend,
                api_key_count,
            ));
        }
        Ok(items)
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<ProjectWithBindings>> {
        let row = sqlx::query_as::<_, Project>(
            "SELECT id, name, description, icon, is_default, is_enabled, expires_at, rpm_limit, spend_limit_nanos, allow_all_models, feature_overrides_json, created_at, updated_at FROM projects WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let model_ids = list_project_model_ids(&self.pool, id).await?;
        let spend = load_project_spend(&self.pool, id).await?;
        let api_key_count = count_project_api_keys(&self.pool, id).await?;
        Ok(Some(project_with_bindings(
            row,
            model_ids,
            spend,
            api_key_count,
        )))
    }

    async fn get_default(&self) -> anyhow::Result<Option<ProjectWithBindings>> {
        let id =
            sqlx::query_scalar::<_, String>("SELECT id FROM projects WHERE is_default = 1 LIMIT 1")
                .fetch_optional(&self.pool)
                .await?;
        match id {
            Some(id) => self.get(&id).await,
            None => Ok(None),
        }
    }

    async fn create(&self, input: CreateProject) -> anyhow::Result<ProjectWithBindings> {
        let id = stravia_runtime_contract::identifier::new_id();
        let spend_limit_nanos = parse_spend_limit(input.spend_limit.as_deref())?;
        let (allow_all_models, model_ids) =
            crate::storage::resolve_create_model_scope(input.allow_all_models, &input.model_ids)?;
        let is_enabled = input.is_enabled.unwrap_or(true);
        let mut connection = self.pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO projects (id, name, description, is_default, is_enabled, expires_at, rpm_limit, spend_limit_nanos, allow_all_models, icon, feature_overrides_json) VALUES (?, ?, ?, 0, ?, ?, ?, ?, ?, ?, '{}')",
        )
        .bind(&id)
        .bind(input.name.trim())
        .bind(input.description.trim())
        .bind(is_enabled)
        .bind(
            input
                .expires_at
                .as_ref()
                .map(|v| v.trim())
                .filter(|v| !v.is_empty()),
        )
        .bind(input.rpm_limit)
        .bind(spend_limit_nanos)
        .bind(allow_all_models)
        .bind(input.icon)
        .execute(&mut *connection)
        .await?;
        replace_project_models_tx(&mut connection, &id, &model_ids).await?;
        connection.commit().await?;
        self.get(&id).await?.context("project missing after create")
    }

    async fn update(&self, id: &str, input: UpdateProject) -> anyhow::Result<ProjectWithBindings> {
        let mut connection = self.pool.begin_write().await?;
        let current = sqlx::query_as::<_, Project>(
            "SELECT id, name, description, icon, is_default, is_enabled, expires_at, rpm_limit, spend_limit_nanos, allow_all_models, feature_overrides_json, created_at, updated_at FROM projects WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&mut *connection)
        .await?
        .context("project not found for update")?;

        let merged = crate::storage::merge_project_update(current, input)?;

        sqlx::query(
            "UPDATE projects SET name=?, description=?, is_enabled=?, expires_at=?, rpm_limit=?, spend_limit_nanos=?, allow_all_models=?, icon=?, updated_at=datetime('now') WHERE id=?",
        )
        .bind(merged.name.trim())
        .bind(merged.description.trim())
        .bind(merged.is_enabled)
        .bind(
            merged
                .expires_at
                .as_ref()
                .map(|v| v.trim())
                .filter(|v| !v.is_empty()),
        )
        .bind(merged.rpm_limit)
        .bind(merged.spend_limit_nanos)
        .bind(merged.allow_all_models)
        .bind(merged.icon)
        .bind(id)
        .execute(&mut *connection)
        .await?;
        if let Some(model_ids) = merged.model_ids.as_deref() {
            replace_project_models_tx(&mut connection, id, model_ids).await?;
        }
        connection.commit().await?;

        self.get(id).await?.context("project missing after update")
    }

    async fn update_feature_overrides(
        &self,
        id: &str,
        feature_overrides: serde_json::Value,
    ) -> anyhow::Result<ProjectWithBindings> {
        if !feature_overrides.is_object() {
            anyhow::bail!("project feature overrides must be a JSON object");
        }
        let encoded = serde_json::to_string(&feature_overrides)?;
        let mut connection = self.pool.begin_write().await?;
        let affected = sqlx::query(
            "UPDATE projects SET feature_overrides_json = ?, updated_at = datetime('now') WHERE id = ?",
        )
        .bind(encoded)
        .bind(id)
        .execute(&mut *connection)
        .await?
        .rows_affected();
        if affected == 0 {
            anyhow::bail!("project not found for update");
        }
        connection.commit().await?;
        self.get(id).await?.context("project missing after update")
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let mut connection = self.pool.begin_write().await?;
        sqlx::query("DELETE FROM projects WHERE id = ?")
            .bind(id)
            .execute(&mut *connection)
            .await?;
        connection.commit().await?;
        Ok(())
    }

    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let row = if let Some(exclude_id) = exclude_id {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM projects WHERE lower(trim(name)) = lower(trim(?)) AND id != ? LIMIT 1",
            )
            .bind(name)
            .bind(exclude_id)
            .fetch_optional(&self.pool)
            .await?
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM projects WHERE lower(trim(name)) = lower(trim(?)) LIMIT 1",
            )
            .bind(name)
            .fetch_optional(&self.pool)
            .await?
        };
        Ok(row.is_some())
    }

    async fn list_api_key_ids_and_names(
        &self,
        project_id: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        Ok(sqlx::query_as::<_, (String, String)>(
            "SELECT id, name FROM api_keys WHERE project_id = ? ORDER BY name ASC, id ASC",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?)
    }
}

fn project_with_bindings(
    row: Project,
    model_ids: Vec<String>,
    spend: ProjectSpend,
    api_key_count: i64,
) -> ProjectWithBindings {
    ProjectWithBindings {
        id: row.id,
        name: row.name,
        description: row.description,
        icon: row.icon,
        is_default: row.is_default,
        is_enabled: row.is_enabled,
        expires_at: row.expires_at,
        rpm_limit: row.rpm_limit,
        spend_limit_nanos: row.spend_limit_nanos,
        spend,
        allow_all_models: row.allow_all_models,
        model_ids,
        feature_overrides: row.feature_overrides_json,
        api_key_count,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

async fn list_project_model_ids(
    pool: &SqlitePool,
    project_id: &str,
) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT model_id FROM project_models WHERE project_id = ? ORDER BY model_id ASC",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?)
}

async fn load_all_project_model_ids(
    pool: &SqlitePool,
) -> anyhow::Result<HashMap<String, Vec<String>>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT project_id, model_id FROM project_models ORDER BY project_id ASC, model_id ASC",
    )
    .fetch_all(pool)
    .await?;
    let mut by_project = HashMap::new();
    for (project_id, model_id) in rows {
        by_project
            .entry(project_id)
            .or_insert_with(Vec::new)
            .push(model_id);
    }
    Ok(by_project)
}

async fn replace_project_models_tx(
    connection: &mut sqlx::SqliteConnection<'_>,
    project_id: &str,
    model_ids: &[String],
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM project_models WHERE project_id = ?")
        .bind(project_id)
        .execute(&mut *connection)
        .await?;
    for model_id in crate::storage::normalized_api_key_model_ids(model_ids) {
        sqlx::query("INSERT OR IGNORE INTO project_models (project_id, model_id) VALUES (?, ?)")
            .bind(project_id)
            .bind(model_id)
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

async fn load_project_spend(pool: &SqlitePool, project_id: &str) -> anyhow::Result<ProjectSpend> {
    let row: Option<(i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT spent_custom_nanos, spent_usd_unconverted_nanos, reset_at FROM project_spend WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    Ok(row
        .map(
            |(spent_custom_nanos, spent_usd_unconverted_nanos, reset_at)| ProjectSpend {
                spent_custom_nanos,
                spent_usd_unconverted_nanos,
                reset_at,
            },
        )
        .unwrap_or_default())
}

async fn load_all_project_spends(
    pool: &SqlitePool,
) -> anyhow::Result<HashMap<String, ProjectSpend>> {
    let rows: Vec<(String, i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT project_id, spent_custom_nanos, spent_usd_unconverted_nanos, reset_at FROM project_spend",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(project_id, spent_custom_nanos, spent_usd_unconverted_nanos, reset_at)| {
                (
                    project_id,
                    ProjectSpend {
                        spent_custom_nanos,
                        spent_usd_unconverted_nanos,
                        reset_at,
                    },
                )
            },
        )
        .collect())
}

async fn count_project_api_keys(pool: &SqlitePool, project_id: &str) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM api_keys WHERE project_id = ?")
            .bind(project_id)
            .fetch_one(pool)
            .await?,
    )
}

async fn load_all_project_api_key_counts(
    pool: &SqlitePool,
) -> anyhow::Result<HashMap<String, i64>> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT project_id, COUNT(*) FROM api_keys GROUP BY project_id")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}
