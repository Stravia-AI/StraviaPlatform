//! 用户自定义凭据规则：定义、校验与 SQLite/PostgreSQL 持久化。
//!
//! 规则文本本身就是用户要保护的秘密，因此这些类型刻意不实现 `Debug`。
use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use stravia_runtime_contract::redaction::RedactionError;

use super::detection::CompiledCustomRules;
use super::policy::RedactionPolicy;

/// 自定义规则 ID 前缀；内置规则 ID 不使用该前缀，命中记录与匹配测试据此区分来源。
pub const ID_PREFIX: &str = "custom.";

const MAX_NAME_CHARS: usize = 80;
const MAX_DESCRIPTION_CHARS: usize = 300;
const MAX_TEXT_CHARS: usize = 4096;
const MAX_REGEX_CHARS: usize = 2048;
const MAX_KEYWORDS: usize = 20;
const MAX_KEYWORD_CHARS: usize = 100;
/// 字节熵的理论上限（每字节 8 bit）。
const MAX_MIN_ENTROPY: f64 = 8.0;

/// 自定义规则的两种匹配方式。
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum CustomRuleSpec {
    /// 简易模式：逐字符串精确匹配（区分大小写），命中即整段替换。
    Simple { text: String },
    /// 规则模式：与内置规则一致的正则、提取分组、关键词与最小熵条件。
    Pattern {
        regex: String,
        #[serde(default)]
        secret_group: usize,
        #[serde(default)]
        keywords: Vec<String>,
        #[serde(default)]
        min_entropy: Option<f64>,
    },
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomRuleInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub spec: CustomRuleSpec,
}

fn default_enabled() -> bool {
    true
}

#[derive(Clone, Serialize)]
pub struct CustomRule {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub spec: CustomRuleSpec,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum CustomRuleError {
    #[error("Custom credential rule field `{field}` is invalid ({reason})")]
    Invalid {
        field: &'static str,
        reason: &'static str,
    },
    #[error("Custom credential rule not found")]
    NotFound,
    #[error("Custom credential rule already exists")]
    Conflict,
    #[error("Rule saved, but the result could not be loaded")]
    Committed,
    #[error("Custom credential rule storage failed")]
    Storage,
}

pub(super) fn invalid(field: &'static str, reason: &'static str) -> CustomRuleError {
    CustomRuleError::Invalid { field, reason }
}

fn normalize_metadata(name: &mut String, description: &mut String) -> Result<(), CustomRuleError> {
    *name = name.trim().to_owned();
    *description = description.trim().to_owned();
    if name.is_empty() {
        return Err(invalid("name", "required"));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(invalid("name", "too_long"));
    }
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(invalid("description", "too_long"));
    }

    Ok(())
}
impl CustomRuleInput {
    /// 规整文本字段并以真实检测器编译一遍；保存后的规则一定能被检测路径加载。
    fn validated(mut self) -> Result<Self, CustomRuleError> {
        normalize_metadata(&mut self.name, &mut self.description)?;
        match &mut self.spec {
            CustomRuleSpec::Simple { text } => {
                // 纯空白不是可辨识的凭据，整段替换会破坏所有请求的排版。
                if text.trim().is_empty() {
                    return Err(invalid("text", "required"));
                }
                if text.chars().count() > MAX_TEXT_CHARS {
                    return Err(invalid("text", "too_long"));
                }
            }
            CustomRuleSpec::Pattern {
                regex,
                keywords,
                min_entropy,
                ..
            } => {
                if regex.is_empty() {
                    return Err(invalid("regex", "required"));
                }
                if regex.chars().count() > MAX_REGEX_CHARS {
                    return Err(invalid("regex", "too_long"));
                }
                let mut normalized: Vec<String> =
                    Vec::with_capacity(keywords.len().min(MAX_KEYWORDS));
                for keyword in keywords.iter() {
                    let keyword = keyword.trim();
                    if keyword.is_empty() || normalized.iter().any(|seen| seen == keyword) {
                        continue;
                    }
                    if keyword.chars().count() > MAX_KEYWORD_CHARS {
                        return Err(invalid("keywords", "too_long"));
                    }
                    if normalized.len() == MAX_KEYWORDS {
                        return Err(invalid("keywords", "too_many"));
                    }
                    normalized.push(keyword.to_owned());
                }
                *keywords = normalized;
                if let Some(entropy) = *min_entropy
                    && !(entropy.is_finite() && (0.0..=MAX_MIN_ENTROPY).contains(&entropy))
                {
                    return Err(invalid("min_entropy", "out_of_range"));
                }
            }
        }
        CompiledCustomRules::compile([("", &self.spec)])?;
        Ok(self)
    }
}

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
// 不改变项目规则的命名空间。SQLite 写事务与 PostgreSQL 表写锁将检查和写入串行化，
// 避免两个并发创建同时通过；不为历史重复数据引入破坏性迁移。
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
    name: &str,
    spec: Option<&str>,
    update: bool,
    enabled: bool,
) -> Result<(), CustomRuleError> {
    sqlx::query("LOCK TABLE credential_custom_rules IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *connection)
        .await
        .map_err(storage)?;
    let code = sqlx::query_scalar(CHECK_RULE)
        .bind(id)
        .bind(update)
        .bind(name)
        .bind(
            spec.map(serde_json::from_str::<serde_json::Value>)
                .transpose()
                .map_err(|_| CustomRuleError::Storage)?,
        )
        .bind(enabled)
        .fetch_one(connection)
        .await
        .map_err(storage)?;
    check_result(code)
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
                Backend::Postgres(pool) => {let mut connection=pool.begin().await.map_err(storage)?;check_postgres(&mut connection,id,&name,spec.as_deref(),true,enabled).await?;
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

    /// 按策略编译生效自定义规则（全局自定义规则经项目覆写后 + 该项目内部已启用自定义规则）。
    /// 存储不可读或规则无法加载时失败，由调用方按保护失败处理。
    pub(super) async fn compiled_for_policy(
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

    /// 所有已启用规则（全局 + 项目内部）的编译结果，用于历史命中定位与管理端高亮。
    pub(super) async fn compiled_all_enabled(
        &self,
    ) -> Result<Arc<CompiledCustomRules>, RedactionError> {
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
