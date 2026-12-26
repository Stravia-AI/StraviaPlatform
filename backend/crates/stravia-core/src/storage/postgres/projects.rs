use std::collections::HashMap;

use crate::db::models::{CreateProject, Project, ProjectWithBindings, UpdateProject};
use crate::storage::spend::{self, Owner, postgres as spends};
use crate::storage::traits::{ProjectSpend, ProjectStore};

use super::*;

#[derive(Clone)]
pub(super) struct PostgresProjectStore {
    pub(super) pool: Pool<Postgres>,
}

#[cfg(test)]
#[tokio::test]
async fn project_readback_failure_rolls_back_write() -> anyhow::Result<()> {
    let Ok(url) = std::env::var("DB_URL") else {
        eprintln!("skip PostgreSQL project readback: DB_URL is not set");
        return Ok(());
    };
    let isolated =
        crate::test_support::IsolatedPostgresSchema::connect_latest(&url, "project_readback", 2)
            .await?;
    let result = async {
        sqlx::query("CREATE FUNCTION remove_written_project() RETURNS trigger AS $$ BEGIN UPDATE projects SET description = 'uncommitted' WHERE is_default; DELETE FROM projects WHERE id = NEW.id; RETURN NULL; END; $$ LANGUAGE plpgsql").execute(&isolated.pool).await?;
        sqlx::query("CREATE TRIGGER remove_after_write AFTER INSERT OR UPDATE ON projects FOR EACH ROW WHEN (NEW.name = 'reject-readback') EXECUTE FUNCTION remove_written_project()").execute(&isolated.pool).await?;
        crate::storage::assert_project_readback_rollback(&PostgresProjectStore { pool: isolated.pool.clone() }).await
    }.await;
    isolated.close().await?;
    result
}

const PROJECT_WITH_SPEND: &str =
    "SELECT p.id, p.name, p.description, p.icon, p.is_default, p.is_enabled,
    p.rpm_limit, p.spend_limit_nanos, p.allow_all_models, p.feature_overrides_json,
    to_char(p.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at,
    to_char(p.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at,
    COALESCE(s.spent_custom_nanos, 0) AS spent_custom_nanos,
    COALESCE(s.spent_usd_unconverted_nanos, 0) AS spent_usd_unconverted_nanos,
    s.reset_at, s.reset_policy, s.next_reset_at
    FROM projects p LEFT JOIN project_spend s ON s.project_id = p.id";

#[async_trait]
impl ProjectStore for PostgresProjectStore {
    async fn list(&self) -> anyhow::Result<Vec<ProjectWithBindings>> {
        let rows = sqlx::query_as::<_, spend::ProjectRow>(sqlx::AssertSqlSafe(format!(
            "{PROJECT_WITH_SPEND} ORDER BY p.is_default DESC, p.created_at ASC, p.id ASC"
        )))
        .fetch_all(&self.pool)
        .await?;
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
        let mut connection = self.pool.acquire().await?;
        read_project(&mut connection, id).await
    }

    async fn get_default(&self) -> anyhow::Result<Option<ProjectWithBindings>> {
        let id = sqlx::query_scalar::<_, String>(
            "SELECT id FROM projects WHERE is_default = TRUE LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        match id {
            Some(id) => self.get(&id).await,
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
        let mut tx = self.pool.begin().await?;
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
        .await?;
        replace_project_models_tx(&mut tx, &id, &model_ids).await?;
        if let Some(change) = spend_change {
            spends::change(&mut tx, Owner::Project, &id, change).await?;
        }
        let project = read_project(&mut tx, &id)
            .await?
            .context("project missing after create")?;
        tx.commit().await?;
        Ok(project)
    }

    async fn update(&self, id: &str, input: UpdateProject) -> anyhow::Result<ProjectWithBindings> {
        let mut tx = self.pool.begin().await?;
        if input.spend_reset_policy.is_some() || input.spend_limit.is_some() {
            super::money::lock_spend_change(&mut tx).await?;
        }
        let current = sqlx::query_as::<_, Project>(sqlx::AssertSqlSafe(format!(
            "{PROJECT_WITH_SPEND} WHERE p.id = $1 FOR NO KEY UPDATE OF p"
        )))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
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
        .await?;
        if let Some(change) = merged.spend_change {
            spends::change(&mut tx, Owner::Project, id, change).await?;
        }
        if let Some(model_ids) = merged.model_ids.as_deref() {
            replace_project_models_tx(&mut tx, id, model_ids).await?;
        }
        let project = read_project(&mut tx, id)
            .await?
            .context("project missing after update")?;
        tx.commit().await?;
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
        let mut tx = self.pool.begin().await?;
        let affected = sqlx::query(
            "UPDATE projects SET feature_overrides_json = $1, updated_at = CURRENT_TIMESTAMP WHERE id = $2",
        )
        .bind(sqlx::types::Json(feature_overrides))
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected == 0 {
            anyhow::bail!("project not found for update");
        }
        let project = read_project(&mut tx, id)
            .await?
            .context("project missing after update")?;
        tx.commit().await?;
        Ok(project)
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM projects WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let row = if let Some(exclude_id) = exclude_id {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM projects WHERE lower(trim(name)) = lower(trim($1)) AND id != $2 LIMIT 1",
            )
            .bind(name)
            .bind(exclude_id)
            .fetch_optional(&self.pool)
            .await?
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM projects WHERE lower(trim(name)) = lower(trim($1)) LIMIT 1",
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
            "SELECT id, name FROM api_keys WHERE project_id = $1 ORDER BY name ASC, id ASC",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?)
    }
}

async fn read_project(
    connection: &mut sqlx::PgConnection<'_>,
    id: &str,
) -> anyhow::Result<Option<ProjectWithBindings>> {
    let row = sqlx::query_as::<_, spend::ProjectRow>(sqlx::AssertSqlSafe(format!(
        "{PROJECT_WITH_SPEND} WHERE p.id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *connection)
    .await?;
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
    pool: &mut sqlx::PgConnection<'_>,
    project_id: &str,
) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT model_id FROM project_models WHERE project_id = $1 ORDER BY model_id ASC",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?)
}

async fn load_all_project_model_ids(
    pool: &Pool<Postgres>,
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
    tx: &mut sqlx::PgConnection<'_>,
    project_id: &str,
    model_ids: &[String],
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM project_models WHERE project_id = $1")
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
    for model_id in crate::storage::normalized_api_key_model_ids(model_ids) {
        sqlx::query(
            "INSERT INTO project_models (project_id, model_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(project_id)
        .bind(model_id)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

async fn count_project_api_keys(
    pool: &mut sqlx::PgConnection<'_>,
    project_id: &str,
) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM api_keys WHERE project_id = $1")
            .bind(project_id)
            .fetch_one(pool)
            .await?,
    )
}

async fn load_all_project_api_key_counts(
    pool: &Pool<Postgres>,
) -> anyhow::Result<HashMap<String, i64>> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT project_id, COUNT(*) FROM api_keys GROUP BY project_id")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}
