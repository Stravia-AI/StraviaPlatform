use std::collections::HashMap;

use crate::db::models::{CreateProject, Project, ProjectWithBindings, UpdateProject};
use crate::storage::spend::{self, Owner};
use crate::storage::traits::{ProjectSpend, ProjectStore};

use super::*;

const PROJECT_WITH_SPEND: &str =
    "SELECT p.id, p.name, p.description, p.icon, p.is_default, p.is_enabled,
    p.rpm_limit, p.spend_limit_nanos, p.allow_all_models, p.feature_overrides_json,
    to_char(p.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at,
    to_char(p.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at,
    COALESCE(s.spent_custom_nanos, 0) AS spent_custom_nanos,
    COALESCE(s.spent_usd_unconverted_nanos, 0) AS spent_usd_unconverted_nanos,
    to_char(s.reset_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS reset_at,
    s.reset_policy, floor(extract(epoch FROM s.next_reset_at))::bigint AS next_reset_at
    FROM projects p LEFT JOIN spend_ledgers s ON s.owner_kind=2 AND s.owner_id = p.id
    WHERE p.tenant_id='default' ORDER BY p.is_default DESC, p.created_at ASC, p.id ASC";

const PROJECT_BY_ID: &str = r#"SELECT p.id, p.name, p.description, p.icon, p.is_default, p.is_enabled,
    p.rpm_limit, p.spend_limit_nanos, p.allow_all_models, p.feature_overrides_json,
    to_char(p.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at,
    to_char(p.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at,
    COALESCE(s.spent_custom_nanos, 0) AS spent_custom_nanos,
    COALESCE(s.spent_usd_unconverted_nanos, 0) AS spent_usd_unconverted_nanos,
    to_char(s.reset_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS reset_at,
    s.reset_policy, floor(extract(epoch FROM s.next_reset_at))::bigint AS next_reset_at
    FROM projects p LEFT JOIN spend_ledgers s ON s.owner_kind=2 AND s.owner_id = p.id
    WHERE p.id=$1 AND p.tenant_id='default'"#;

#[async_trait]
impl ProjectStore for Pg18DomainStore {
    async fn list(&self) -> anyhow::Result<Vec<ProjectWithBindings>> {
        let rows = sqlx::query_as::<_, spend::ProjectRow>(PROJECT_WITH_SPEND)
            .fetch_all(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?;
        let now = chrono::Utc::now().timestamp();
        let mut model_ids = load_all_project_model_ids(&self.pool).await?;
        let mut key_counts = load_all_project_api_key_counts(&self.pool).await?;
        let mut items = Vec::with_capacity(rows.len());
        for spend::ProjectRow {
            project: row,
            mut spend,
        } in rows
        {
            let project_model_ids = model_ids.remove(&row.id).unwrap_or_default();
            spend.advance(now)?;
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
        let mut connection = self
            .pool
            .primary()
            .acquire()
            .await
            .map_err(map_sqlx_error)?;
        read_project(&mut connection, id).await
    }

    async fn get_default(&self) -> anyhow::Result<Option<ProjectWithBindings>> {
        let id = sqlx::query_scalar::<_, String>(
            "SELECT id FROM projects WHERE tenant_id='default' AND is_default = TRUE LIMIT 1",
        )
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        match id {
            Some(id) => ProjectStore::get(self, &id).await,
            None => Ok(None),
        }
    }

    async fn create(&self, input: CreateProject) -> anyhow::Result<ProjectWithBindings> {
        let id = stravia_runtime_contract::identifier::new_id();
        let (spend_limit_nanos, spend_change) = spend::merge_limit(
            None,
            Some(input.spend_limit),
            input.spend_reset_policy.map(Some),
        )?;
        let (allow_all_models, model_ids) =
            crate::storage::resolve_create_model_scope(input.allow_all_models, &input.model_ids)?;
        let is_enabled = input.is_enabled.unwrap_or(true);
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query(
            "INSERT INTO projects (id, name, description, is_default, is_enabled, rpm_limit, spend_limit_nanos, allow_all_models, icon, feature_overrides_json) VALUES ($1, $2, $3, FALSE, $4, $5, $6, $7, $8, '{}'::jsonb)",
        )
        .bind(&id)
        .bind(input.name.trim())
        .bind(input.description.trim())
        .bind(is_enabled)
        .bind(input.rpm_limit)
        .bind(spend_limit_nanos)
        .bind(allow_all_models)
        .bind(input.icon)
        .execute(&mut *tx)
        .await.map_err(map_sqlx_error)?;
        replace_project_models_tx(&mut tx, &id, &model_ids).await?;
        if let Some(change) = spend_change {
            spends::change(&mut tx, Owner::Project, &id, change).await?;
        }
        let project = read_project(&mut tx, &id)
            .await?
            .context("project missing after create")?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(project)
    }

    async fn update(&self, id: &str, input: UpdateProject) -> anyhow::Result<ProjectWithBindings> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let current = sqlx::query_as::<_, Project>("SELECT id,name,description,icon,is_default,is_enabled,rpm_limit,spend_limit_nanos,allow_all_models,feature_overrides_json,
          to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') AS created_at,
          to_char(updated_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') AS updated_at FROM projects WHERE id=$1 FOR NO KEY UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await.map_err(map_sqlx_error)?
        .context("project not found for update")?;
        let merged = crate::storage::merge_project_update(current, input)?;

        sqlx::query(
            "UPDATE projects SET name=$1, description=$2, is_enabled=$3, rpm_limit=$4, spend_limit_nanos=$5, allow_all_models=$6, icon=$7, updated_at=CURRENT_TIMESTAMP WHERE id=$8",
        )
        .bind(merged.name.trim())
        .bind(merged.description.trim())
        .bind(merged.is_enabled)
        .bind(merged.rpm_limit)
        .bind(merged.spend_limit_nanos)
        .bind(merged.allow_all_models)
        .bind(merged.icon)
        .bind(id)
        .execute(&mut *tx)
        .await.map_err(map_sqlx_error)?;
        if let Some(change) = merged.spend_change {
            spends::change(&mut tx, Owner::Project, id, change).await?;
        }
        if let Some(model_ids) = merged.model_ids.as_deref() {
            replace_project_models_tx(&mut tx, id, model_ids).await?;
        }
        let project = read_project(&mut tx, id)
            .await?
            .context("project missing after update")?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(project)
    }

    async fn update_feature_overrides(
        &self,
        id: &str,
        feature_overrides: serde_json::Value,
    ) -> anyhow::Result<ProjectWithBindings> {
        if !feature_overrides.is_object() {
            anyhow::bail!("project feature overrides must be a JSON object");
        }
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let affected = sqlx::query(
            "UPDATE projects SET feature_overrides_json = $1, updated_at = CURRENT_TIMESTAMP WHERE id = $2",
        )
        .bind(sqlx::types::Json(feature_overrides))
        .bind(id)
        .execute(&mut *tx)
        .await.map_err(map_sqlx_error)?
        .rows_affected();
        if affected == 0 {
            anyhow::bail!("project not found for update");
        }
        let project = read_project(&mut tx, id)
            .await?
            .context("project missing after update")?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(project)
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        spends::delete_owner(self, Owner::Project, id).await
    }

    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let row = if let Some(exclude_id) = exclude_id {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM projects WHERE tenant_id='default' AND lower(trim(name)) = lower(trim($1)) AND id != $2 LIMIT 1",
            )
            .bind(name)
            .bind(exclude_id)
            .fetch_optional(self.pool.primary())
            .await.map_err(map_sqlx_error)?
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM projects WHERE tenant_id='default' AND lower(trim(name)) = lower(trim($1)) LIMIT 1",
            )
            .bind(name)
            .fetch_optional(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?
        };
        Ok(row.is_some())
    }

    async fn list_api_key_ids_and_names(
        &self,
        project_id: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        Ok(sqlx::query_as::<_, (String, String)>(
            "SELECT id, name FROM api_keys WHERE project_id = $1 ORDER BY name ASC, id ASC",
        )
        .bind(project_id)
        .fetch_all(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?)
    }
}

async fn read_project(
    connection: &mut Connection,
    id: &str,
) -> anyhow::Result<Option<ProjectWithBindings>> {
    let row = sqlx::query_as::<_, spend::ProjectRow>(PROJECT_BY_ID)
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(map_sqlx_error)?;
    let Some(spend::ProjectRow {
        project: row,
        mut spend,
    }) = row
    else {
        return Ok(None);
    };
    spend.advance(chrono::Utc::now().timestamp())?;
    let model_ids = list_project_model_ids(connection, id).await?;
    let api_key_count = count_project_api_keys(connection, id).await?;
    Ok(Some(project_with_bindings(
        row,
        model_ids,
        spend,
        api_key_count,
    )))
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
    pool: &mut Connection,
    project_id: &str,
) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT model_id FROM project_models WHERE project_id = $1 ORDER BY model_id ASC",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(map_sqlx_error)?)
}

async fn load_all_project_model_ids(pool: &DbPool) -> anyhow::Result<HashMap<String, Vec<String>>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT project_id, model_id FROM project_models ORDER BY project_id ASC, model_id ASC",
    )
    .fetch_all(pool.primary())
    .await
    .map_err(map_sqlx_error)?;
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
    tx: &mut Connection,
    project_id: &str,
    model_ids: &[String],
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM project_models WHERE project_id = $1")
        .bind(project_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
    for model_id in crate::storage::normalized_api_key_model_ids(model_ids) {
        sqlx::query(
            "INSERT INTO project_models (project_id, model_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(project_id)
        .bind(model_id)
        .execute(&mut *tx)
        .await.map_err(map_sqlx_error)?;
    }
    Ok(())
}

async fn count_project_api_keys(pool: &mut Connection, project_id: &str) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM api_keys WHERE project_id = $1")
            .bind(project_id)
            .fetch_one(pool)
            .await
            .map_err(map_sqlx_error)?,
    )
}

async fn load_all_project_api_key_counts(pool: &DbPool) -> anyhow::Result<HashMap<String, i64>> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT project_id, COUNT(*) FROM api_keys GROUP BY project_id")
            .fetch_all(pool.primary())
            .await
            .map_err(map_sqlx_error)?;
    Ok(rows.into_iter().collect())
}
