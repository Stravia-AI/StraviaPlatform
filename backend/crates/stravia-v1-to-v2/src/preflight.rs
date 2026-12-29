//! 只在临时快照上按目标库语义检查；不把列值、驱动错误或冲突名称带入报告。
#[cfg(test)]
mod tests;

use super::{MigrationError, Pg, Safe};
use anyhow::{Result, bail};
use serde_json::{Value, json};

pub fn violation(table: &str, column: &str, category: &str, fields: Value) -> MigrationError {
    let mut error = MigrationError::dirty(format!("{table}.{column}: {category}"), table);
    if let MigrationError::DirtyData { report, .. } = &mut error {
        report.details.insert("column".into(), json!(column));
        report.details.insert("category".into(), json!(category));
        if let Value::Object(fields) = fields {
            report.details.extend(fields);
        }
    }
    error
}

pub fn row(table: &str, column: &str, category: &str, rowid: i64) -> MigrationError {
    violation(table, column, category, json!({"rowid":rowid}))
}

pub async fn json_columns(db: &mut Pg, table: &str, columns: &[&str]) -> Result<()> {
    if columns.is_empty() {
        return Ok(());
    }
    // 交给 PostgreSQL 解析转义（包括键、嵌套对象及合法的双反斜杠），不匹配源码子串。
    let values = columns
        .iter()
        .map(|c| format!("('{c}', s.\"{c}\")"))
        .collect::<Vec<_>>()
        .join(",");
    let bad: Option<(i64, String, String)> = sqlx::query_as(Safe(format!(
        "SELECT s._source_row, v.col, (pg_input_error_info(v.val,'jsonb')).sql_error_code
         FROM _stravia_v1_{table} s CROSS JOIN LATERAL (VALUES {values}) v(col,val)
         WHERE NOT pg_input_is_valid(v.val,'jsonb') LIMIT 1"
    )))
    .fetch_optional(db)
    .await?;
    if let Some((id, column, code)) = bad {
        bail!(invalid_json(table, &column, &code, id));
    }
    Ok(())
}

pub fn invalid_json(table: &str, column: &str, code: &str, id: i64) -> MigrationError {
    row(
        table,
        column,
        if code == "22P05" {
            "json_nul"
        } else {
            "invalid_jsonb"
        },
        id,
    )
}

pub async fn constraints(db: &mut Pg, staging: crate::Staging) -> Result<()> {
    for (table, pk, column) in [
        ("settings", "name", "updated_at"),
        ("providers", "id", "priority"),
        ("provider_oauth_credentials", "provider_id", "created_at"),
        ("provider_oauth_credentials", "provider_id", "updated_at"),
        ("models", "id", "priority"),
    ] {
        let ids: Vec<String> = sqlx::query_scalar(Safe(format!(
            "SELECT coalesce({pk},'rowid:'||_source_row) FROM _stravia_v1_{table} WHERE {column} IS NULL ORDER BY {pk}"
        )))
        .fetch_all(&mut *db)
        .await?;
        if !ids.is_empty() {
            bail!(violation(
                table,
                column,
                "not_null",
                json!({"invalid_rows":ids.len(),"ids":ids})
            ));
        }
    }
    // GROUP BY 将 NULL project_id 聚为一组，恰好对应全局规则的部分唯一索引。
    for (table, scope) in [
        ("api_keys", "project_id,"),
        ("providers", ""),
        ("web_providers", ""),
        ("credential_custom_rules", "project_id,"),
    ] {
        let groups: Vec<Vec<String>> = sqlx::query_scalar(Safe(format!(
            "SELECT array_agg(coalesce(id,'rowid:'||_source_row) ORDER BY id) FROM _stravia_v1_{table}
             GROUP BY {scope} lower(btrim(name)) HAVING count(*)>1 ORDER BY min(id)"
        )))
        .fetch_all(&mut *db)
        .await?;
        if !groups.is_empty() {
            bail!(violation(
                table,
                "name",
                "duplicate_name",
                json!({"groups":groups})
            ));
        }
    }
    // 这些折叠投影中的 JSON 强转不经过普通列映射。
    for table in ["api_key_spend", "project_spend", "user_spend"] {
        json_columns(db, table, &["reset_policy"]).await?;
    }
    json_columns(db, "provider_allowance_suspensions", &["triggered_keys"]).await?;
    vectors(db, staging).await
}

pub(super) async fn check_tokens(db: &mut Pg, table: &str, key: &str) -> Result<()> {
    let bad: Option<(i64, String)> = sqlx::query_as(Safe(format!(
        "SELECT {key}::bigint, (pg_input_error_info(tokens,'tsvector')).sql_error_code
         FROM {table} WHERE NOT pg_input_is_valid(tokens,'tsvector') LIMIT 1"
    )))
    .fetch_optional(&mut *db)
    .await?;
    if let Some((id, code)) = bad {
        let category = if code == "54000" {
            "tsvector_too_large"
        } else {
            "invalid_tsvector"
        };
        bail!(row("history_search_segments", "tokens", category, id));
    }
    Ok(())
}

pub async fn vectors(db: &mut Pg, staging: crate::Staging) -> Result<()> {
    if sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NOT NULL")
        .bind(if staging == crate::Staging::Shared {
            "_stravia_v1_search_words"
        } else {
            "pg_temp._stravia_v1_search_words"
        })
        .fetch_one(&mut *db)
        .await?
    {
        return Ok(());
    }
    check_tokens(db, "_stravia_v1_history_search_segments", "id").await?;
    // 只有 v1 PostgreSQL 源没有 FTS5 词位游标。
    // array_to_tsvector 的 20 位偏移上限按去重后的词项字节数计算，不含引号、空格和词位。
    staging.ddl(db, "CREATE TEMP TABLE _stravia_v1_pg_words AS
        SELECT interaction_id, count(DISTINCT id) n, array_agg(DISTINCT word) FILTER (WHERE word IS NOT NULL) words
        FROM _stravia_v1_history_search_segments LEFT JOIN LATERAL unnest(tsvector_to_array(tokens::tsvector)) word ON true
        GROUP BY interaction_id".into()).await?;
    let bad: Option<String> = sqlx::query_scalar(
        "SELECT interaction_id FROM _stravia_v1_pg_words WHERE (SELECT sum(octet_length(w)) FROM unnest(words) w) >= 1048576 LIMIT 1"
    ).fetch_optional(&mut *db).await?;
    if let Some(id) = bad {
        bail!(violation(
            "history_search_interactions",
            "merged_tokens",
            "tsvector_too_large",
            json!({"interaction_id":id})
        ));
    }
    staging.ddl(db,"CREATE TEMP VIEW _stravia_v1_search_words AS SELECT interaction_id,n,array_to_tsvector(words) merged FROM _stravia_v1_pg_words".into()).await
}
