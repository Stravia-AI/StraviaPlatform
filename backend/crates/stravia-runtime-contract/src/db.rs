//! 与具体数据库驱动无关的中性数据库能力、值、行、错误与事务 SPI 契约。
//!
//! 本模块位于 `stravia-runtime-contract`，**严禁**出现 `sqlx`、`tokio-postgres`、
//! `deadpool-postgres` 或 `rusqlite` 等驱动类型；所有 PostgreSQL 18 具体实现均收口于
//! `stravia-db`。

use std::borrow::Cow;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use uuid::Uuid;

/// 服务端/嵌入式 PostgreSQL 18 启动能力探测快照。
///
/// 社区版 `0001_baseline.sql` 依赖 3 项官方 contrib（`btree_gin`、`btree_gist`、`pg_trgm`），
/// 服务端按需启用 `pg_stat_statements` 与 `pg_prewarm`；全栈零第三方外部扩展。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbCapabilities {
    /// PostgreSQL 数值版本号（例如 18.7 对应 `180007`）。
    pub server_version_num: i32,
    /// PostgreSQL 版本字符串（例如 `"18.7"`）。
    pub server_version: String,
    /// 当前数据库排序规则提供方（期望 `"builtin"`）。
    pub locale_provider: String,
    /// Tier 1 官方 contrib：`btree_gin` 是否可用。
    pub has_btree_gin: bool,
    /// Tier 1 官方 contrib：`btree_gist` 是否可用。
    pub has_btree_gist: bool,
    /// Tier 1 官方 contrib：`pg_trgm` 是否可用。
    pub has_pg_trgm: bool,
    /// Tier 1 官方 contrib：`pg_stat_statements` 是否可用。
    pub has_pg_stat_statements: bool,
    /// Tier 1 官方 contrib：`pg_prewarm` 是否可用。
    pub has_pg_prewarm: bool,
    /// 实例是否编译启用了 `--with-lz4`（支持 `default_toast_compression = 'lz4'`）。
    pub has_lz4_toast: bool,
    /// 是否具备 PG 17+ 内置 `C.UTF-8` 排序规则（`collprovider = 'b'`）。
    pub has_builtin_c_utf8: bool,
    /// `pg_available_extensions` 中可见扩展名列表（按字典序升序）。
    pub available_extensions: Vec<String>,
    /// 是否运行于桌面端嵌入式 PG 18 Sidecar 模式。
    pub is_embedded_sidecar: bool,
}

impl DbCapabilities {
    /// 核验是否满足 Stravia PG 18 Clean-Slate 最低运行基线。
    pub fn meets_pg18_baseline(&self) -> bool {
        self.server_version_num >= 180_000
            && self.has_btree_gin
            && self.has_btree_gist
            && self.has_pg_trgm
            && self.has_builtin_c_utf8
    }

    /// 核验 5 项 Tier 1 官方 contrib 是否全部在实例中可用。
    pub fn has_all_tier1_contrib(&self) -> bool {
        self.has_btree_gin
            && self.has_btree_gist
            && self.has_pg_trgm
            && self.has_pg_stat_statements
            && self.has_pg_prewarm
    }
}

/// 驱动无关的 SQL 参数与结果列值枚举。
#[derive(Debug, Clone, PartialEq)]
pub enum DbValue<'a> {
    Null,
    Bool(bool),
    I16(i16),
    I32(i32),
    I64(i64),
    F64(f64),
    Text(Cow<'a, str>),
    Bytes(Cow<'a, [u8]>),
    Json(Cow<'a, JsonValue>),
    Timestamptz(DateTime<Utc>),
    Date(NaiveDate),
    Uuid(Uuid),
    TextArray(Cow<'a, [String]>),
    I64Array(Cow<'a, [i64]>),
}

impl<'a> DbValue<'a> {
    pub fn text(value: impl Into<Cow<'a, str>>) -> Self {
        Self::Text(value.into())
    }

    pub fn bytes(value: impl Into<Cow<'a, [u8]>>) -> Self {
        Self::Bytes(value.into())
    }

    pub fn json(value: JsonValue) -> Self {
        Self::Json(Cow::Owned(value))
    }

    pub fn json_ref(value: &'a JsonValue) -> Self {
        Self::Json(Cow::Borrowed(value))
    }

    pub fn text_array(value: impl Into<Cow<'a, [String]>>) -> Self {
        Self::TextArray(value.into())
    }

    pub fn i64_array(value: impl Into<Cow<'a, [i64]>>) -> Self {
        Self::I64Array(value.into())
    }

    /// 转换为拥有所有权的 `'static` 值，便于跨越查询结果边界存储。
    pub fn into_owned(self) -> DbValue<'static> {
        match self {
            Self::Null => DbValue::Null,
            Self::Bool(v) => DbValue::Bool(v),
            Self::I16(v) => DbValue::I16(v),
            Self::I32(v) => DbValue::I32(v),
            Self::I64(v) => DbValue::I64(v),
            Self::F64(v) => DbValue::F64(v),
            Self::Text(v) => DbValue::Text(Cow::Owned(v.into_owned())),
            Self::Bytes(v) => DbValue::Bytes(Cow::Owned(v.into_owned())),
            Self::Json(v) => DbValue::Json(Cow::Owned(v.into_owned())),
            Self::Timestamptz(v) => DbValue::Timestamptz(v),
            Self::Date(v) => DbValue::Date(v),
            Self::Uuid(v) => DbValue::Uuid(v),
            Self::TextArray(v) => DbValue::TextArray(Cow::Owned(v.into_owned())),
            Self::I64Array(v) => DbValue::I64Array(Cow::Owned(v.into_owned())),
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "bool",
            Self::I16(_) => "i16",
            Self::I32(_) => "i32",
            Self::I64(_) => "i64",
            Self::F64(_) => "f64",
            Self::Text(_) => "text",
            Self::Bytes(_) => "bytes",
            Self::Json(_) => "json",
            Self::Timestamptz(_) => "timestamptz",
            Self::Date(_) => "date",
            Self::Uuid(_) => "uuid",
            Self::TextArray(_) => "text[]",
            Self::I64Array(_) => "i64[]",
        }
    }
}

/// 驱动无关的查询结果行。
#[derive(Debug, Clone, PartialEq)]
pub struct DbRow {
    columns: Vec<(String, DbValue<'static>)>,
}

impl DbRow {
    pub fn new(columns: Vec<(String, DbValue<'static>)>) -> Self {
        Self { columns }
    }

    pub fn len(&self) -> usize {
        self.columns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    pub fn columns(&self) -> &[(String, DbValue<'static>)] {
        &self.columns
    }

    pub fn get(&self, col: &str) -> Result<&DbValue<'static>, DbError> {
        self.columns
            .iter()
            .find(|(name, _)| name == col)
            .map(|(_, value)| value)
            .ok_or_else(|| DbError::Decode {
                column: col.to_owned(),
                message: "column not found".to_owned(),
            })
    }

    fn mismatch(col: &str, expected: &str, actual: &DbValue<'_>) -> DbError {
        DbError::Decode {
            column: col.to_owned(),
            message: format!("expected {expected}, got {}", actual.type_name()),
        }
    }

    pub fn get_bool(&self, col: &str) -> Result<bool, DbError> {
        match self.get(col)? {
            DbValue::Bool(v) => Ok(*v),
            other => Err(Self::mismatch(col, "bool", other)),
        }
    }

    pub fn get_opt_bool(&self, col: &str) -> Result<Option<bool>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::Bool(v) => Ok(Some(*v)),
            other => Err(Self::mismatch(col, "optional bool", other)),
        }
    }

    pub fn get_i16(&self, col: &str) -> Result<i16, DbError> {
        match self.get(col)? {
            DbValue::I16(v) => Ok(*v),
            other => Err(Self::mismatch(col, "i16", other)),
        }
    }

    pub fn get_opt_i16(&self, col: &str) -> Result<Option<i16>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::I16(v) => Ok(Some(*v)),
            other => Err(Self::mismatch(col, "optional i16", other)),
        }
    }

    pub fn get_i32(&self, col: &str) -> Result<i32, DbError> {
        match self.get(col)? {
            DbValue::I32(v) => Ok(*v),
            other => Err(Self::mismatch(col, "i32", other)),
        }
    }

    pub fn get_opt_i32(&self, col: &str) -> Result<Option<i32>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::I32(v) => Ok(Some(*v)),
            other => Err(Self::mismatch(col, "optional i32", other)),
        }
    }

    pub fn get_i64(&self, col: &str) -> Result<i64, DbError> {
        match self.get(col)? {
            DbValue::I64(v) => Ok(*v),
            DbValue::I32(v) => Ok(i64::from(*v)),
            DbValue::I16(v) => Ok(i64::from(*v)),
            other => Err(Self::mismatch(col, "i64", other)),
        }
    }

    pub fn get_opt_i64(&self, col: &str) -> Result<Option<i64>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::I64(v) => Ok(Some(*v)),
            DbValue::I32(v) => Ok(Some(i64::from(*v))),
            DbValue::I16(v) => Ok(Some(i64::from(*v))),
            other => Err(Self::mismatch(col, "optional i64", other)),
        }
    }

    pub fn get_f64(&self, col: &str) -> Result<f64, DbError> {
        match self.get(col)? {
            DbValue::F64(v) => Ok(*v),
            other => Err(Self::mismatch(col, "f64", other)),
        }
    }

    pub fn get_opt_f64(&self, col: &str) -> Result<Option<f64>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::F64(v) => Ok(Some(*v)),
            other => Err(Self::mismatch(col, "optional f64", other)),
        }
    }

    pub fn get_str(&self, col: &str) -> Result<&str, DbError> {
        match self.get(col)? {
            DbValue::Text(v) => Ok(v.as_ref()),
            other => Err(Self::mismatch(col, "text", other)),
        }
    }

    pub fn get_opt_str(&self, col: &str) -> Result<Option<&str>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::Text(v) => Ok(Some(v.as_ref())),
            other => Err(Self::mismatch(col, "optional text", other)),
        }
    }

    pub fn get_bytes(&self, col: &str) -> Result<&[u8], DbError> {
        match self.get(col)? {
            DbValue::Bytes(v) => Ok(v.as_ref()),
            other => Err(Self::mismatch(col, "bytes", other)),
        }
    }

    pub fn get_opt_bytes(&self, col: &str) -> Result<Option<&[u8]>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::Bytes(v) => Ok(Some(v.as_ref())),
            other => Err(Self::mismatch(col, "optional bytes", other)),
        }
    }

    pub fn get_json(&self, col: &str) -> Result<&JsonValue, DbError> {
        match self.get(col)? {
            DbValue::Json(v) => Ok(v.as_ref()),
            other => Err(Self::mismatch(col, "json", other)),
        }
    }

    pub fn get_opt_json(&self, col: &str) -> Result<Option<&JsonValue>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::Json(v) => Ok(Some(v.as_ref())),
            other => Err(Self::mismatch(col, "optional json", other)),
        }
    }

    pub fn get_timestamptz(&self, col: &str) -> Result<DateTime<Utc>, DbError> {
        match self.get(col)? {
            DbValue::Timestamptz(v) => Ok(*v),
            other => Err(Self::mismatch(col, "timestamptz", other)),
        }
    }

    pub fn get_opt_timestamptz(&self, col: &str) -> Result<Option<DateTime<Utc>>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::Timestamptz(v) => Ok(Some(*v)),
            other => Err(Self::mismatch(col, "optional timestamptz", other)),
        }
    }

    pub fn get_date(&self, col: &str) -> Result<NaiveDate, DbError> {
        match self.get(col)? {
            DbValue::Date(v) => Ok(*v),
            other => Err(Self::mismatch(col, "date", other)),
        }
    }

    pub fn get_opt_date(&self, col: &str) -> Result<Option<NaiveDate>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::Date(v) => Ok(Some(*v)),
            other => Err(Self::mismatch(col, "optional date", other)),
        }
    }

    pub fn get_uuid(&self, col: &str) -> Result<Uuid, DbError> {
        match self.get(col)? {
            DbValue::Uuid(v) => Ok(*v),
            other => Err(Self::mismatch(col, "uuid", other)),
        }
    }

    pub fn get_opt_uuid(&self, col: &str) -> Result<Option<Uuid>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::Uuid(v) => Ok(Some(*v)),
            other => Err(Self::mismatch(col, "optional uuid", other)),
        }
    }

    pub fn get_text_array(&self, col: &str) -> Result<&[String], DbError> {
        match self.get(col)? {
            DbValue::TextArray(v) => Ok(v.as_ref()),
            other => Err(Self::mismatch(col, "text[]", other)),
        }
    }

    pub fn get_opt_text_array(&self, col: &str) -> Result<Option<&[String]>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::TextArray(v) => Ok(Some(v.as_ref())),
            other => Err(Self::mismatch(col, "optional text[]", other)),
        }
    }

    pub fn get_i64_array(&self, col: &str) -> Result<&[i64], DbError> {
        match self.get(col)? {
            DbValue::I64Array(v) => Ok(v.as_ref()),
            other => Err(Self::mismatch(col, "i64[]", other)),
        }
    }

    pub fn get_opt_i64_array(&self, col: &str) -> Result<Option<&[i64]>, DbError> {
        match self.get(col)? {
            DbValue::Null => Ok(None),
            DbValue::I64Array(v) => Ok(Some(v.as_ref())),
            other => Err(Self::mismatch(col, "optional i64[]", other)),
        }
    }
}

/// 驱动无关的数据库错误枚举（统一映射 PostgreSQL SQLSTATE）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DbError {
    /// SQLSTATE `23505`（`unique_violation`）。
    #[error("database unique violation ({constraint:?}): {message}")]
    UniqueViolation {
        constraint: Option<String>,
        message: String,
    },
    /// SQLSTATE `23503`（`foreign_key_violation`）。
    #[error("database foreign key violation ({constraint:?}): {message}")]
    ForeignKeyViolation {
        constraint: Option<String>,
        message: String,
    },
    /// SQLSTATE `23P01`（`exclusion_violation`，例如 PG 18 `WITHOUT OVERLAPS` 冲突）。
    #[error("database exclusion violation ({constraint:?}): {message}")]
    ExclusionViolation {
        constraint: Option<String>,
        message: String,
    },
    /// SQLSTATE `23514`（`check_violation`）。
    #[error("database check violation ({constraint:?}): {message}")]
    CheckViolation {
        constraint: Option<String>,
        message: String,
    },
    /// SQLSTATE `23502`（`not_null_violation`）。
    #[error("database not-null violation ({column:?}): {message}")]
    NotNullViolation {
        column: Option<String>,
        message: String,
    },
    /// SQLSTATE `40001`（序列化失败）或 `40P01`（死锁），可重试。
    #[error("database serialization or deadlock retryable error: {0}")]
    SerializationConflict(String),
    /// 结果列缺失或类型解码失败。
    #[error("database column decode error for '{column}': {message}")]
    Decode { column: String, message: String },
    /// 连接池获取或网络连接异常。
    #[error("database connection error: {0}")]
    Connection(String),
    /// 其他数据库错误。
    #[error("database error: {0}")]
    Other(String),
}

impl DbError {
    /// 是否属于可安全重试的事务并发冲突（序列化失败 / 死锁）。
    pub fn is_retryable_conflict(&self) -> bool {
        matches!(self, Self::SerializationConflict(_))
    }
}

/// 跨层中性事务句柄（同时满足 EE `ReadPinTx` 语义）。
///
/// 由 `stravia-db` 在内部封装 `sqlx::Transaction<'_, Postgres>`，但签名完全不暴露
/// 任何 `sqlx` 类型；调用方只能在宿主提供的当前事务内执行参数化 SQL，不得提交或回滚。
///
/// # 支持的列类型与强转契约
/// 直接解码支持：`NULL`、`BOOL`、`INT2`/`4`/`8`、`FLOAT4`/`8`、`TEXT`/`VARCHAR`/`BPCHAR`/`NAME`/`CHAR`（OID 18 单字节）、
/// `BYTEA`、`JSON`/`JSONB`、`TIMESTAMPTZ`、`DATE`、`UUID`、`TEXT[]`、`INT8[]`。
/// 对于 PostgreSQL 专用类型（`INET`、`NUMERIC`、`TSTZRANGE`、`XID8`），调用方须在 SQL 投影中
/// 显式强转为 `::text`（或 `::bigint`/`::double precision`），避免返回 `DbError::Decode`。
#[async_trait::async_trait]
pub trait ExtensionTx: Send {
    async fn execute(&mut self, sql: &str, params: &[DbValue<'_>]) -> Result<u64, DbError>;
    async fn fetch_optional(
        &mut self,
        sql: &str,
        params: &[DbValue<'_>],
    ) -> Result<Option<DbRow>, DbError>;
    async fn fetch_all(&mut self, sql: &str, params: &[DbValue<'_>])
    -> Result<Vec<DbRow>, DbError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_row_accessors_decode_and_reject_mismatches() {
        let now = Utc::now();
        let id = Uuid::now_v7();
        let row = DbRow::new(vec![
            ("flag".into(), DbValue::Bool(true)),
            ("count".into(), DbValue::I32(42)),
            ("total".into(), DbValue::I64(9001)),
            ("label".into(), DbValue::text("ok")),
            ("opt".into(), DbValue::Null),
            ("at".into(), DbValue::Timestamptz(now)),
            ("id".into(), DbValue::Uuid(id)),
            ("tags".into(), DbValue::text_array(vec!["a".into()])),
            ("opt_tags".into(), DbValue::Null),
            ("nums".into(), DbValue::i64_array(vec![1, 2])),
            ("opt_nums".into(), DbValue::Null),
        ]);

        assert!(row.get_bool("flag").expect("bool"));
        assert_eq!(row.get_i32("count").expect("i32"), 42);
        assert_eq!(row.get_i64("count").expect("i32 widens to i64"), 42);
        assert_eq!(row.get_i64("total").expect("i64"), 9001);
        assert_eq!(row.get_str("label").expect("text"), "ok");
        assert_eq!(row.get_opt_str("opt").expect("null"), None);
        assert_eq!(row.get_timestamptz("at").expect("timestamptz"), now);
        assert_eq!(row.get_uuid("id").expect("uuid"), id);
        assert_eq!(row.get_text_array("tags").expect("text[]"), &["a"]);
        assert_eq!(
            row.get_opt_text_array("tags").expect("opt text[]"),
            Some(&["a".to_owned()][..])
        );
        assert_eq!(
            row.get_opt_text_array("opt_tags").expect("null text[]"),
            None
        );
        assert_eq!(row.get_i64_array("nums").expect("i64[]"), &[1, 2]);
        assert_eq!(
            row.get_opt_i64_array("nums").expect("opt i64[]"),
            Some(&[1_i64, 2][..])
        );
        assert_eq!(row.get_opt_i64_array("opt_nums").expect("null i64[]"), None);

        assert!(matches!(
            row.get_i32("label"),
            Err(DbError::Decode { column, .. }) if column == "label"
        ));
        assert!(matches!(
            row.get_str("missing"),
            Err(DbError::Decode { column, .. }) if column == "missing"
        ));
    }

    #[test]
    fn contract_manifest_has_zero_db_driver_dependencies() {
        let manifest = include_str!("../Cargo.toml");
        for forbidden in [
            "sqlx",
            "tokio-postgres",
            "deadpool-postgres",
            "rusqlite",
            "stravia-db",
            "stravia-sql",
        ] {
            assert!(
                !manifest.contains(forbidden),
                "stravia-runtime-contract/Cargo.toml must not depend on {forbidden}"
            );
        }
    }
}
