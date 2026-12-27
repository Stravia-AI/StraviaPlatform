use super::*;
use parking_lot::Mutex;
use std::collections::HashMap;

// sqlx 要求静态 SQL；列清单用宏拼接为字面量，避免动态字符串。
macro_rules! columns {
    (pg) => {
        "id, project_id, name, description, enabled, spec::text, (extract(epoch FROM created_at)*1000)::bigint AS created_at, (extract(epoch FROM updated_at)*1000)::bigint AS updated_at"
    };
    () => {
        "id, project_id, name, description, enabled, spec, created_at, updated_at"
    };
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    project_id: Option<String>,
    name: String,
    description: String,
    enabled: bool,
    spec: String,
    created_at: i64,
    updated_at: i64,
}

impl Row {
    fn into_rule(self) -> Result<CustomRule, CustomRuleError> {
        Ok(CustomRule {
            spec: serde_json::from_str(&self.spec).map_err(|_| CustomRuleError::Storage)?,
            id: self.id,
            project_id: self.project_id,
            name: self.name,
            description: self.description,
            enabled: self.enabled,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

enum Backend {
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
}

struct Cached {
    /// 规则 ID 与原始 spec；任一变化都会使已编译规则失效，避免依赖时间戳精度。
    fingerprint: Vec<(String, String)>,
    compiled: Arc<CompiledCustomRules>,
}

pub struct SqlCustomRuleStore {
    backend: Backend,
    scoped_cache: Mutex<HashMap<Option<String>, Cached>>,
    all_enabled_cache: Mutex<Option<Cached>>,
}

fn storage(error: sqlx::Error) -> CustomRuleError {
    if error
        .as_database_error()
        .is_some_and(|error| error.is_unique_violation())
    {
        CustomRuleError::Conflict
    } else {
        CustomRuleError::Storage
    }
}
// SQLite 写事务将检查和写入串行化，不为历史重复数据引入破坏性迁移。
// 先判定目标存在性；省略定义时，按事务中实际保留的定义检查冲突。
const CHECK_RULE:&str="WITH current_rule AS (SELECT spec FROM credential_custom_rules WHERE project_id IS NULL AND id=$1)
 SELECT CASE WHEN $2 AND NOT EXISTS(SELECT 1 FROM current_rule) THEN 1
 WHEN EXISTS(SELECT 1 FROM credential_custom_rules WHERE project_id IS NULL AND id<>$1
 AND (name=$3 OR (($5 OR CAST($4 AS TEXT) IS NOT NULL) AND spec=COALESCE($4,(SELECT spec FROM current_rule))))) THEN 2 ELSE 0 END";
fn check_result(code: i32) -> Result<(), CustomRuleError> {
    match code {
        0 => Ok(()),
        1 => Err(CustomRuleError::NotFound),
        _ => Err(CustomRuleError::Conflict),
    }
}
async fn check_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    id: &str,
    name: &str,
    spec: Option<&str>,
    update: bool,
    enabled: bool,
) -> Result<(), CustomRuleError> {
    let code = sqlx::query_scalar(CHECK_RULE)
        .bind(id)
        .bind(update)
        .bind(name)
        .bind(spec)
        .bind(enabled)
        .fetch_one(connection)
        .await
        .map_err(storage)?;
    check_result(code)
}
async fn check_postgres(
    connection: &mut sqlx::PgConnection<'_>,
    id: &str,
    spec: Option<&str>,
    update: bool,
    enabled: bool,
) -> Result<(), CustomRuleError> {
    // 名称由基线的作用域部分唯一索引裁决。定义没有唯一索引；编辑时先锁定目标，
    // 再按 JSONB 等值哈希串行化相同定义，等锁后用新快照复查（哈希碰撞不误报）。
    let current = if update {
        Some(sqlx::query_scalar::<_, String>(
            "SELECT spec::text FROM credential_custom_rules WHERE project_id IS NULL AND id=$1 FOR UPDATE",
        ).bind(id).fetch_optional(&mut *connection).await.map_err(storage)?.ok_or(CustomRuleError::NotFound)?)
    } else {
        None
    };
    let Some(spec) = spec.or_else(|| current.as_deref().filter(|_| enabled)) else {
        return Ok(());
    };
    sqlx::query("SELECT pg_advisory_xact_lock(jsonb_hash_extended($1::jsonb, 47))")
        .bind(spec)
        .execute(&mut *connection)
        .await
        .map_err(storage)?;
    let duplicate: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM credential_custom_rules WHERE project_id IS NULL AND id<>$1 AND spec=$2::jsonb)",
    ).bind(id).bind(spec).fetch_one(connection).await.map_err(storage)?;
    if duplicate {
        Err(CustomRuleError::Conflict)
    } else {
        Ok(())
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl SqlCustomRuleStore {
    pub fn sqlite(pool: sqlx::SqlitePool) -> Self {
        Self::new(Backend::Sqlite(pool))
    }

    pub fn postgres(pool: sqlx::PgPool) -> Self {
        Self::new(Backend::Postgres(pool))
    }

    fn new(backend: Backend) -> Self {
        Self {
            backend,
            scoped_cache: Mutex::new(HashMap::new()),
            all_enabled_cache: Mutex::new(None),
        }
    }

    pub async fn global_ids(&self) -> Result<Vec<String>, CustomRuleError> {
        const SQL: &str = "SELECT id FROM credential_custom_rules WHERE project_id IS NULL";
        match &self.backend {
            Backend::Sqlite(pool) => sqlx::query_scalar(SQL).fetch_all(pool).await,
            Backend::Postgres(pool) => sqlx::query_scalar(SQL).fetch_all(pool).await,
        }
        .map_err(storage)
    }
    async fn global_rows(&self) -> Result<Vec<Row>, CustomRuleError> {
        const SQL: &str = concat!(
            "SELECT ",
            columns!(),
            " FROM credential_custom_rules WHERE project_id IS NULL ORDER BY created_at, id"
        );
        match &self.backend {
            Backend::Sqlite(pool) => sqlx::query_as(SQL).fetch_all(pool).await,
            Backend::Postgres(pool) => {
                sqlx::query_as(concat!(
                    "SELECT ",
                    columns!(pg),
                    " FROM credential_custom_rules WHERE project_id IS NULL ORDER BY created_at,id"
                ))
                .fetch_all(pool)
                .await
            }
        }
        .map_err(storage)
    }

    async fn project_rows(&self, project_id: &str) -> Result<Vec<Row>, CustomRuleError> {
        match &self.backend {
            Backend::Sqlite(pool) => {
                sqlx::query_as(concat!(
                    "SELECT ",
                    columns!(),
                    " FROM credential_custom_rules WHERE project_id = ? ORDER BY created_at, id"
                ))
                .bind(project_id)
                .fetch_all(pool)
                .await
            }
            Backend::Postgres(pool) => {
                sqlx::query_as(concat!(
                    "SELECT ",
                    columns!(pg),
                    " FROM credential_custom_rules WHERE project_id = $1 ORDER BY created_at, id"
                ))
                .bind(project_id)
                .fetch_all(pool)
                .await
            }
        }
        .map_err(storage)
    }

    async fn all_rows(&self) -> Result<Vec<Row>, CustomRuleError> {
        const SQL: &str = concat!(
            "SELECT ",
            columns!(),
            " FROM credential_custom_rules ORDER BY created_at, id"
        );
        match &self.backend {
            Backend::Sqlite(pool) => sqlx::query_as(SQL).fetch_all(pool).await,
            Backend::Postgres(pool) => {
                sqlx::query_as(concat!(
                    "SELECT ",
                    columns!(pg),
                    " FROM credential_custom_rules ORDER BY created_at,id"
                ))
                .fetch_all(pool)
                .await
            }
        }
        .map_err(storage)
    }

    pub async fn list(&self) -> Result<Vec<CustomRule>, CustomRuleError> {
        self.global_rows()
            .await?
            .into_iter()
            .map(Row::into_rule)
            .collect()
    }

    pub async fn list_for_project(
        &self,
        project_id: &str,
    ) -> Result<Vec<CustomRule>, CustomRuleError> {
        self.project_rows(project_id)
            .await?
            .into_iter()
            .map(Row::into_rule)
            .collect()
    }

    pub async fn create(&self, input: CustomRuleInput) -> Result<CustomRule, CustomRuleError> {
        self.create_scoped(None, input).await
    }

    pub async fn create_for_project(
        &self,
        project_id: &str,
        input: CustomRuleInput,
    ) -> Result<CustomRule, CustomRuleError> {
        self.create_scoped(Some(project_id), input).await
    }

    async fn create_scoped(
        &self,
        project_id: Option<&str>,
        input: CustomRuleInput,
    ) -> Result<CustomRule, CustomRuleError> {
        let input = input.validated()?;
        let id = format!("{ID_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let spec = serde_json::to_string(&input.spec).map_err(|_| CustomRuleError::Storage)?;
        let now = now();
        match &self.backend {
            Backend::Sqlite(pool) => {
                let mut connection = pool.begin_write().await.map_err(storage)?;
                if project_id.is_none() {
                    check_sqlite(
                        &mut connection,
                        &id,
                        &input.name,
                        Some(&spec),
                        false,
                        input.enabled,
                    )
                    .await?;
                }
                sqlx::query(concat!(
                    "INSERT INTO credential_custom_rules (",
                    columns!(),
                    ") VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .bind(&id)
                .bind(project_id)
                .bind(&input.name)
                .bind(&input.description)
                .bind(input.enabled)
                .bind(&spec)
                .bind(now)
                .bind(now)
                .execute(&mut *connection)
                .await
                .map_err(storage)?;
                connection.commit().await
            }
            Backend::Postgres(pool) => {
                let mut connection = pool.begin().await.map_err(storage)?;
                if project_id.is_none() {
                    check_postgres(
                        &mut connection,
                        &id,
                        Some(&spec),
                        false,
                        input.enabled,
                    )
                    .await?;
                }
                sqlx::query(concat!(
                    "INSERT INTO credential_custom_rules (",
                    columns!(),
                    ") VALUES ($1, $2, $3, $4, $5, $6::jsonb, to_timestamp($7::bigint / 1000.0), to_timestamp($8::bigint / 1000.0))"
                ))
                .bind(&id)
                .bind(project_id)
                .bind(&input.name)
                .bind(&input.description)
                .bind(input.enabled)
                .bind(&spec)
                .bind(now)
                .bind(now)
                .execute(&mut *connection)
                .await
                .map_err(storage)?;
                connection.commit().await
            }
        }
        .map_err(storage)?;
        Ok(CustomRule {
            id,
            project_id: project_id.map(str::to_owned),
            name: input.name,
            description: input.description,
            enabled: input.enabled,
            spec: input.spec,
            created_at: now,
            updated_at: now,
        })
    }

    pub async fn update(
        &self,
        id: &str,
        input: CustomRuleInput,
    ) -> Result<CustomRule, CustomRuleError> {
        self.edit(
            id,
            input.name,
            input.description,
            input.enabled,
            Some(input.spec),
        )
        .await
    }
    pub async fn edit(
        &self,
        id: &str,
        mut name: String,
        mut description: String,
        enabled: bool,
        spec: Option<CustomRuleSpec>,
    ) -> Result<CustomRule, CustomRuleError> {
        let spec = if let Some(spec) = spec {
            let input = CustomRuleInput {
                name,
                description,
                enabled,
                spec,
            }
            .validated()?;
            name = input.name;
            description = input.description;
            Some(serde_json::to_string(&input.spec).map_err(|_| CustomRuleError::Storage)?)
        } else {
            normalize_metadata(&mut name, &mut description)?;
            None
        };
        let row: Option<Row> =
            match &self.backend {
                Backend::Sqlite(pool) => {
                    let mut connection = pool.begin_write().await.map_err(storage)?;
                    check_sqlite(&mut connection,id,&name,spec.as_deref(),true,enabled).await?;
                    let row = sqlx::query_as(concat!(
                    "UPDATE credential_custom_rules SET name = ?, description = ?, enabled = ?, \
                         spec = COALESCE(?,spec), updated_at = ? WHERE id = ? AND project_id IS NULL RETURNING ",
                    columns!()
                ))
                .bind(&name)
                .bind(&description)
                .bind(enabled)
                .bind(&spec)
                .bind(now())
                .bind(id)
                .fetch_optional(&mut *connection)
                .await
                .map_err(storage)?;
                    connection.commit().await.map_err(storage)?;
                    Ok(row)
                }
                Backend::Postgres(pool) => {let mut connection=pool.begin().await.map_err(storage)?;check_postgres(&mut connection,id,spec.as_deref(),true,enabled).await?;
                    let row=sqlx::query_as(concat!(
                    "UPDATE credential_custom_rules SET name = $1, description = $2, enabled = $3, \
                     spec = COALESCE($4::jsonb,spec), updated_at = to_timestamp($5::bigint / 1000.0) WHERE id = $6 AND project_id IS NULL RETURNING ",
                    columns!(pg)
                ))
                .bind(&name)
                .bind(&description)
                .bind(enabled)
                .bind(&spec)
                .bind(now())
                .bind(id)
                .fetch_optional(&mut *connection).await.map_err(storage)?; connection.commit().await.map_err(storage)?;Ok::<_,sqlx::Error>(row)},
            }
            .map_err(storage)?;
        row.ok_or(CustomRuleError::NotFound)?
            .into_rule()
            .map_err(|_| CustomRuleError::Committed)
    }

    pub async fn update_for_project(
        &self,
        project_id: &str,
        id: &str,
        input: CustomRuleInput,
    ) -> Result<CustomRule, CustomRuleError> {
        let input = input.validated()?;
        let spec = serde_json::to_string(&input.spec).map_err(|_| CustomRuleError::Storage)?;
        let row: Option<Row> =
            match &self.backend {
                Backend::Sqlite(pool) => {
                    let mut connection = pool.begin_write().await.map_err(storage)?;
                    let row = sqlx::query_as(concat!(
                    "UPDATE credential_custom_rules SET name = ?, description = ?, enabled = ?, \
                     spec = ?, updated_at = ? WHERE id = ? AND project_id = ? RETURNING ",
                    columns!()
                ))
                .bind(&input.name)
                .bind(&input.description)
                .bind(input.enabled)
                .bind(&spec)
                .bind(now())
                .bind(id)
                .bind(project_id)
                .fetch_optional(&mut *connection)
                .await
                .map_err(storage)?;
                    connection.commit().await.map_err(storage)?;
                    Ok(row)
                }
                Backend::Postgres(pool) => sqlx::query_as(concat!(
                    "UPDATE credential_custom_rules SET name = $1, description = $2, enabled = $3, \
                 spec = $4::jsonb, updated_at = to_timestamp($5::bigint / 1000.0) WHERE id = $6 AND project_id = $7 RETURNING ",
                    columns!(pg)
                ))
                .bind(&input.name)
                .bind(&input.description)
                .bind(input.enabled)
                .bind(&spec)
                .bind(now())
                .bind(id)
                .bind(project_id)
                .fetch_optional(pool)
                .await,
            }
            .map_err(storage)?;
        row.ok_or(CustomRuleError::NotFound)?.into_rule()
    }

    pub async fn delete(&self, id: &str) -> Result<(), CustomRuleError> {
        let affected = match &self.backend {
            Backend::Sqlite(pool) => {
                let mut connection = pool.begin_write().await.map_err(storage)?;
                let result = sqlx::query(
                    "DELETE FROM credential_custom_rules WHERE id = ? AND project_id IS NULL",
                )
                .bind(id)
                .execute(&mut *connection)
                .await
                .map_err(storage)?;
                connection.commit().await.map_err(storage)?;
                Ok(result.rows_affected())
            }
            Backend::Postgres(pool) => sqlx::query(
                "DELETE FROM credential_custom_rules WHERE id = $1 AND project_id IS NULL",
            )
            .bind(id)
            .execute(pool)
            .await
            .map(|result| result.rows_affected()),
        }
        .map_err(storage)?;
        if affected == 0 {
            return Err(CustomRuleError::NotFound);
        }
        Ok(())
    }

    pub async fn delete_for_project(
        &self,
        project_id: &str,
        id: &str,
    ) -> Result<(), CustomRuleError> {
        let affected = match &self.backend {
            Backend::Sqlite(pool) => {
                let mut connection = pool.begin_write().await.map_err(storage)?;
                let result = sqlx::query(
                    "DELETE FROM credential_custom_rules WHERE id = ? AND project_id = ?",
                )
                .bind(id)
                .bind(project_id)
                .execute(&mut *connection)
                .await
                .map_err(storage)?;
                connection.commit().await.map_err(storage)?;
                Ok(result.rows_affected())
            }
            Backend::Postgres(pool) => {
                sqlx::query("DELETE FROM credential_custom_rules WHERE id = $1 AND project_id = $2")
                    .bind(id)
                    .bind(project_id)
                    .execute(pool)
                    .await
                    .map(|result| result.rows_affected())
            }
        }
        .map_err(storage)?;
        if affected == 0 {
            return Err(CustomRuleError::NotFound);
        }
        Ok(())
    }

    /// 历史规则没有版本指纹；在命中之后编辑过的规则不能作为原文覆盖证明。
    pub async fn unchanged_enabled(
        &self,
        required: &HashMap<&str, i64>,
    ) -> Result<bool, CustomRuleError> {
        if required.is_empty() {
            return Ok(true);
        }
        let sql = "SELECT id,updated_at FROM credential_custom_rules WHERE enabled";
        let rows: Vec<(String, i64)> = match &self.backend {
            Backend::Sqlite(pool) => sqlx::query_as(sql).fetch_all(pool).await,
            Backend::Postgres(pool) => sqlx::query_as("SELECT id,(extract(epoch FROM updated_at)*1000)::bigint FROM credential_custom_rules WHERE enabled").fetch_all(pool).await,
        }
        .map_err(storage)?;
        Ok(rows
            .iter()
            .filter(|(id, at)| {
                required
                    .get(id.as_str())
                    .is_some_and(|created| at < created)
            })
            .count()
            == required.len())
    }
}

#[async_trait::async_trait]
impl CustomRuleStore for SqlCustomRuleStore {
    /// 按策略编译生效自定义规则（全局自定义规则经项目覆写后 + 该项目内部已启用自定义规则）。
    /// 存储不可读或规则无法加载时失败，由调用方按保护失败处理。
    async fn compiled_for_policy(
        &self,
        policy: &RedactionPolicy,
    ) -> Result<Arc<CompiledCustomRules>, RedactionError> {
        let global = self
            .global_rows()
            .await
            .map_err(|_| RedactionError::Storage)?;
        let mut effective_rows: Vec<Row> = global
            .into_iter()
            .filter(|row| {
                policy
                    .global_custom_rule_overrides
                    .get(&row.id)
                    .copied()
                    .unwrap_or(row.enabled)
            })
            .collect();
        if let Some(project_id) = policy.project_id.as_deref() {
            let project_rows = self
                .project_rows(project_id)
                .await
                .map_err(|_| RedactionError::Storage)?;
            effective_rows.extend(project_rows.into_iter().filter(|row| row.enabled));
        }

        let fingerprint: Vec<_> = effective_rows
            .iter()
            .map(|row| (row.id.clone(), row.spec.clone()))
            .collect();
        if let Some(cached) = self.scoped_cache.lock().get(&policy.project_id)
            && cached.fingerprint == fingerprint
        {
            return Ok(Arc::clone(&cached.compiled));
        }
        let rules = effective_rows
            .into_iter()
            .map(Row::into_rule)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| RedactionError::Storage)?;
        let compiled = Arc::new(
            CompiledCustomRules::compile(rules.iter().map(|rule| (rule.id.as_str(), &rule.spec)))
                .map_err(|_| RedactionError::Detection)?,
        );
        self.scoped_cache.lock().insert(
            policy.project_id.clone(),
            Cached {
                fingerprint,
                compiled: Arc::clone(&compiled),
            },
        );
        Ok(compiled)
    }

    /// 所有已启用规则（全局 + 项目内部）的编译结果，用于历史命中定位与管理端高亮。
    async fn compiled_all_enabled(&self) -> Result<Arc<CompiledCustomRules>, RedactionError> {
        let mut rows = self.all_rows().await.map_err(|_| RedactionError::Storage)?;
        rows.retain(|row| row.enabled);
        let fingerprint: Vec<_> = rows
            .iter()
            .map(|row| (row.id.clone(), row.spec.clone()))
            .collect();
        if let Some(cached) = &*self.all_enabled_cache.lock()
            && cached.fingerprint == fingerprint
        {
            return Ok(Arc::clone(&cached.compiled));
        }
        let rules = rows
            .into_iter()
            .map(Row::into_rule)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| RedactionError::Storage)?;
        let compiled = Arc::new(
            CompiledCustomRules::compile(rules.iter().map(|rule| (rule.id.as_str(), &rule.spec)))
                .map_err(|_| RedactionError::Detection)?,
        );
        *self.all_enabled_cache.lock() = Some(Cached {
            fingerprint,
            compiled: Arc::clone(&compiled),
        });
        Ok(compiled)
    }
}
