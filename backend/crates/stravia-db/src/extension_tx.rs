//! 基于 `sqlx::Transaction<'_, Postgres>` 的中性 [`ExtensionTx`] 实现与编解码层。
//!
//! 覆盖全部基础与复合类型（`NULL`、`BOOL`、`INT2`/`4`/`8`、`FLOAT4`/`8`、`TEXT`、`BYTEA`、
//! `JSON`/`JSONB`、`TIMESTAMPTZ`、`DATE`、`UUID`、`TEXT[]`、`INT8[]`）以及完整 PostgreSQL SQLSTATE 映射。

use std::borrow::Cow;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value as JsonValue;
use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::postgres::{PgArgumentBuffer, PgArguments, PgRow, PgTypeInfo, types::Oid};
use sqlx::{Column, Encode, Postgres, Row, Transaction, Type, TypeInfo, ValueRef};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::{DbError, DbRow, DbValue, ExtensionTx};
use uuid::Uuid;

/// 在 PostgreSQL 扩展查询协议中发送 `OID = 0`（UNSPECIFIED）的 NULL 参数，
/// 让服务器按目标列类型自动推导，兼容 `UUID`、`TIMESTAMPTZ`、`JSONB`、`INT4`/`8` 等任意列。
struct PgUntypedNull;

impl Type<Postgres> for PgUntypedNull {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(Oid(0))
    }
}

impl<'q> Encode<'q, Postgres> for PgUntypedNull {
    fn encode_by_ref(&self, _buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        Ok(IsNull::Yes)
    }
}

/// 封装 PostgreSQL 事务并提供零 `sqlx` 的 [`ExtensionTx`] 视图。
pub struct PgExtensionTx<'c> {
    tx: Transaction<'c, Postgres>,
}

impl<'c> PgExtensionTx<'c> {
    pub fn new(tx: Transaction<'c, Postgres>) -> Self {
        Self { tx }
    }

    /// 供 `stravia-db` 内部调用访问底层事务句柄（不对外透传给 `stravia-runtime-contract`）。
    pub fn as_inner_mut(&mut self) -> &mut Transaction<'c, Postgres> {
        &mut self.tx
    }

    pub async fn commit(self) -> Result<(), DbError> {
        self.tx.commit().await.map_err(map_sqlx_error)
    }

    pub async fn rollback(self) -> Result<(), DbError> {
        self.tx.rollback().await.map_err(map_sqlx_error)
    }
}

#[async_trait::async_trait]
impl ExtensionTx for PgExtensionTx<'_> {
    async fn execute(&mut self, sql: &str, params: &[DbValue<'_>]) -> Result<u64, DbError> {
        // ExtensionTx 仅用于受信任的宿主/扩展参数化 SQL 模板，动态值一律通过 params ($1..$N) 绑定。
        let query = bind_params(sqlx::query(sqlx::AssertSqlSafe(sql)), params);
        let done = query.execute(&mut *self.tx).await.map_err(map_sqlx_error)?;
        Ok(done.rows_affected())
    }

    async fn fetch_optional(
        &mut self,
        sql: &str,
        params: &[DbValue<'_>],
    ) -> Result<Option<DbRow>, DbError> {
        let query = bind_params(sqlx::query(sqlx::AssertSqlSafe(sql)), params);
        let row = query
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(map_sqlx_error)?;
        row.map(|r| decode_pg_row(&r)).transpose()
    }

    async fn fetch_all(
        &mut self,
        sql: &str,
        params: &[DbValue<'_>],
    ) -> Result<Vec<DbRow>, DbError> {
        let query = bind_params(sqlx::query(sqlx::AssertSqlSafe(sql)), params);
        let rows = query
            .fetch_all(&mut *self.tx)
            .await
            .map_err(map_sqlx_error)?;
        rows.iter().map(decode_pg_row).collect()
    }
}

/// 将中性参数切片逐项绑定到 `sqlx::query::Query`。
pub(crate) fn bind_params<'q>(
    mut query: sqlx::query::Query<'q, Postgres, PgArguments>,
    params: &'q [DbValue<'q>],
) -> sqlx::query::Query<'q, Postgres, PgArguments> {
    for param in params {
        query = match param {
            DbValue::Null => query.bind(PgUntypedNull),
            DbValue::Bool(v) => query.bind(*v),
            DbValue::I16(v) => query.bind(*v),
            DbValue::I32(v) => query.bind(*v),
            DbValue::I64(v) => query.bind(*v),
            DbValue::F64(v) => query.bind(*v),
            DbValue::Text(v) => query.bind(v.as_ref()),
            DbValue::Bytes(v) => query.bind(v.as_ref()),
            DbValue::Json(v) => query.bind(sqlx::types::Json(v.as_ref())),
            DbValue::Timestamptz(v) => query.bind(*v),
            DbValue::Date(v) => query.bind(*v),
            DbValue::Uuid(v) => query.bind(*v),
            DbValue::TextArray(v) => query.bind(v.as_ref()),
            DbValue::I64Array(v) => query.bind(v.as_ref()),
        };
    }
    query
}

/// 将 `PgRow` 全部列动态解码为驱动无关的 [`DbRow`]。
///
/// 支持直接解码：`BOOL`、`INT2`/`4`/`8`、`FLOAT4`/`8`、`TEXT`/`VARCHAR`/`BPCHAR`/`NAME`/`UNKNOWN`、
/// `CHAR`（OID 18 单字节内部字符，通过 `i8` 解码为单字符文本）、`BYTEA`、`JSON`/`JSONB`、
/// `TIMESTAMPTZ`、`DATE`、`UUID`、`TEXT[]`/`VARCHAR[]`、`INT8[]`。
/// 对于 `INET`、`NUMERIC`、`TSTZRANGE`、`XID8` 等 PostgreSQL 专用类型，
/// 调用方须在 SQL 投影中显式强转（例如 `::text`、`::bigint` 或 `::double precision`）。
pub(crate) fn decode_pg_row(row: &PgRow) -> Result<DbRow, DbError> {
    let mut columns = Vec::with_capacity(row.len());
    for (idx, col) in row.columns().iter().enumerate() {
        let col_name = col.name().to_owned();
        let raw = row.try_get_raw(idx).map_err(|err| DbError::Decode {
            column: col_name.clone(),
            message: err.to_string(),
        })?;
        if raw.is_null() {
            columns.push((col_name, DbValue::Null));
            continue;
        }

        let type_name = col.type_info().name();
        let value = match type_name {
            "BOOL" => DbValue::Bool(get_col::<bool>(row, idx, &col_name)?),
            "INT2" => DbValue::I16(get_col::<i16>(row, idx, &col_name)?),
            "INT4" => DbValue::I32(get_col::<i32>(row, idx, &col_name)?),
            "INT8" => DbValue::I64(get_col::<i64>(row, idx, &col_name)?),
            "FLOAT4" => DbValue::F64(f64::from(get_col::<f32>(row, idx, &col_name)?)),
            "FLOAT8" => DbValue::F64(get_col::<f64>(row, idx, &col_name)?),
            "\"CHAR\"" | "CHAR" => {
                // PostgreSQL 内部单字节 `"char"` (OID 18，sqlx PgTypeInfo::CHAR.name() 为 "\"CHAR\"")。
                let raw_byte = get_col::<i8>(row, idx, &col_name)? as u8;
                DbValue::Text(Cow::Owned(char::from(raw_byte).to_string()))
            }
            "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" | "UNKNOWN" => {
                DbValue::Text(Cow::Owned(get_col::<String>(row, idx, &col_name)?))
            }
            "BYTEA" => DbValue::Bytes(Cow::Owned(get_col::<Vec<u8>>(row, idx, &col_name)?)),
            "JSON" | "JSONB" => {
                let json = get_col::<sqlx::types::Json<JsonValue>>(row, idx, &col_name)?;
                DbValue::Json(Cow::Owned(json.0))
            }
            "TIMESTAMPTZ" => DbValue::Timestamptz(get_col::<DateTime<Utc>>(row, idx, &col_name)?),
            "DATE" => DbValue::Date(get_col::<NaiveDate>(row, idx, &col_name)?),
            "UUID" => DbValue::Uuid(get_col::<Uuid>(row, idx, &col_name)?),
            "TEXT[]" | "VARCHAR[]" | "_TEXT" | "_VARCHAR" => {
                DbValue::TextArray(Cow::Owned(get_col::<Vec<String>>(row, idx, &col_name)?))
            }
            "INT8[]" | "_INT8" => {
                DbValue::I64Array(Cow::Owned(get_col::<Vec<i64>>(row, idx, &col_name)?))
            }
            other => {
                return Err(DbError::Decode {
                    column: col_name,
                    message: format!(
                        "unsupported PostgreSQL column type '{other}' (cast INET/NUMERIC/TSTZRANGE/XID8 explicitly in SQL)"
                    ),
                });
            }
        };
        columns.push((col_name, value));
    }
    Ok(DbRow::new(columns))
}

fn get_col<'r, T>(row: &'r PgRow, idx: usize, col_name: &str) -> Result<T, DbError>
where
    T: sqlx::Decode<'r, Postgres> + Type<Postgres>,
{
    row.try_get::<T, usize>(idx).map_err(|err| DbError::Decode {
        column: col_name.to_owned(),
        message: err.to_string(),
    })
}

/// 将 `sqlx::Error` 精确映射为驱动无关的 [`DbError`]（含 PostgreSQL SQLSTATE 语义）。
pub fn map_sqlx_error(err: sqlx::Error) -> DbError {
    match err {
        sqlx::Error::Database(db_err) => {
            let code = db_err.code().map(|c| c.into_owned());
            let constraint = db_err.constraint().map(str::to_owned);
            // PostgreSQL SQLSTATE 23502 将列名放在协议字段 `c`（PgDatabaseError::column），而非 `n`（constraint）。
            let pg_column = db_err
                .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
                .and_then(|pg| pg.column())
                .map(str::to_owned);
            let message = db_err.message().to_owned();
            match code.as_deref() {
                Some("23505") => DbError::UniqueViolation {
                    constraint,
                    message,
                },
                // PG 18 的 ON DELETE/UPDATE RESTRICT 以 23001 报告同一个外键约束。
                Some("23503" | "23001") => DbError::ForeignKeyViolation {
                    constraint,
                    message,
                },
                Some("23P01") => DbError::ExclusionViolation {
                    constraint,
                    message,
                },
                Some("23514") => DbError::CheckViolation {
                    constraint,
                    message,
                },
                Some("23502") => DbError::NotNullViolation {
                    column: pg_column.or(constraint),
                    message,
                },
                Some("40001") | Some("40P01") => DbError::SerializationConflict(message),
                _ => DbError::Other(match code {
                    Some(c) => format!("[{c}] {message}"),
                    None => message,
                }),
            }
        }
        sqlx::Error::PoolTimedOut => DbError::Connection("connection pool timed out".to_owned()),
        sqlx::Error::PoolClosed => DbError::Connection("connection pool closed".to_owned()),
        sqlx::Error::Io(io_err) => DbError::Connection(io_err.to_string()),
        sqlx::Error::Tls(tls_err) => DbError::Connection(tls_err.to_string()),
        sqlx::Error::Configuration(cfg_err) => DbError::Connection(cfg_err.to_string()),
        sqlx::Error::ColumnNotFound(col) => DbError::Decode {
            column: col,
            message: "column not found".to_owned(),
        },
        sqlx::Error::ColumnDecode { index, source } => DbError::Decode {
            column: index,
            message: source.to_string(),
        },
        other => DbError::Other(other.to_string()),
    }
}
