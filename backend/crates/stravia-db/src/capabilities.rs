//! PostgreSQL 18 启动能力与官方 Tier 1 contrib 扩展只读探测。

use sqlx::{PgPool, Row};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::{DbCapabilities, DbError};

use crate::extension_tx::map_sqlx_error;

/// 探测目标 PostgreSQL 实例版本、5 项 Tier 1 官方 contrib、LZ4 TOAST 支持与内置 `C.UTF-8` 排序规则。
///
/// 全部查询均为只读系统目录视图查询，不产生写事务或副作用。
pub async fn probe_capabilities(
    pool: &PgPool,
    is_embedded_sidecar: bool,
) -> Result<DbCapabilities, DbError> {
    let version_num_str: String = sqlx::query_scalar("SHOW server_version_num")
        .fetch_one(pool)
        .await
        .map_err(map_sqlx_error)?;
    let server_version_num: i32 =
        version_num_str
            .trim()
            .parse()
            .map_err(|err| DbError::Decode {
                column: "server_version_num".to_owned(),
                message: format!("invalid server_version_num '{version_num_str}': {err}"),
            })?;

    let server_version: String = sqlx::query_scalar("SHOW server_version")
        .fetch_one(pool)
        .await
        .map_err(map_sqlx_error)?;

    let raw_locale_provider: String = sqlx::query_scalar(
        "SELECT datlocprovider::text FROM pg_database WHERE datname = current_database()",
    )
    .fetch_one(pool)
    .await
    .map_err(map_sqlx_error)?;
    let locale_provider = match raw_locale_provider.trim() {
        "b" => "builtin".to_owned(),
        "c" => "libc".to_owned(),
        "i" => "icu".to_owned(),
        other => other.to_owned(),
    };

    let ext_rows = sqlx::query("SELECT name FROM pg_available_extensions ORDER BY name ASC")
        .fetch_all(pool)
        .await
        .map_err(map_sqlx_error)?;
    let mut available_extensions = Vec::with_capacity(ext_rows.len());
    for row in ext_rows {
        let name: String = row.try_get("name").map_err(map_sqlx_error)?;
        available_extensions.push(name);
    }

    let has_ext = |target: &str| {
        available_extensions
            .binary_search_by(|s| s.as_str().cmp(target))
            .is_ok()
    };
    let has_btree_gin = has_ext("btree_gin");
    let has_btree_gist = has_ext("btree_gist");
    let has_pg_trgm = has_ext("pg_trgm");
    let has_pg_stat_statements = has_ext("pg_stat_statements");
    let has_pg_prewarm = has_ext("pg_prewarm");

    // 纯只读探测：PostgreSQL 在编译支持 --with-lz4 时会将 'lz4' 列入 default_toast_compression 的 enumvals。
    let has_lz4_toast: bool = sqlx::query_scalar(
        "SELECT COALESCE(setting = 'lz4' OR 'lz4' = ANY(enumvals), FALSE) \
         FROM pg_settings \
         WHERE name = 'default_toast_compression'",
    )
    .fetch_optional(pool)
    .await
    .map_err(map_sqlx_error)?
    .unwrap_or(false);

    // PG 17/18 内置 C.UTF-8 排序规则在 pg_collation 中登记为 collprovider = 'b'、collname = 'pg_c_utf8' / colllocale = 'C.UTF-8'。
    let has_builtin_c_utf8: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
             SELECT 1 FROM pg_collation \
             WHERE collprovider = 'b' \
               AND (collname = 'pg_c_utf8' OR colllocale = 'C.UTF-8') \
         )",
    )
    .fetch_one(pool)
    .await
    .map_err(map_sqlx_error)?;

    Ok(DbCapabilities {
        server_version_num,
        server_version,
        locale_provider,
        has_btree_gin,
        has_btree_gist,
        has_pg_trgm,
        has_pg_stat_statements,
        has_pg_prewarm,
        has_lz4_toast,
        has_builtin_c_utf8,
        available_extensions,
        is_embedded_sidecar,
    })
}
