//! PostgreSQL 18 连接池配置与 `direct_url` / `listen_url` 双通道分流策略。
//!
//! 当服务端前置 `PgBouncer >= 1.26.2` `transaction` 模式连接池承载 OLTP 业务主池时：
//! - 业务查询与短事务走 `database_url`；
//! - 启动迁移与维护会话级咨询锁（`pg_advisory_lock`）走 `effective_direct_url()`；
//! - `PgNotifyHub`（`LISTEN/NOTIFY`）走 `effective_listen_url()`；
//!
//! 若未显式配置可选 URL，则透明回退至主 `database_url`。

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use stravia_runtime_contract::db::DbError;
use url::Url;

/// 运行部署档位：对齐规格书 §6.8 服务端外部 PG 18 与桌面端嵌入式 Sidecar 双档连接基线。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbConnectProfile {
    /// 生产/开发外部 PostgreSQL 18（默认主池 32 连接）。
    Server,
    /// 桌面端嵌入式 PG 18 Sidecar（默认主池 8 连接，匹配 Sidecar `max_connections = 12–16`）。
    DesktopSidecar,
}

impl DbConnectProfile {
    pub const fn default_max_connections(self) -> u32 {
        match self {
            Self::Server => 32,
            Self::DesktopSidecar => 8,
        }
    }

    pub const fn default_min_connections(self) -> u32 {
        match self {
            Self::Server => 2,
            Self::DesktopSidecar => 1,
        }
    }

    pub const fn is_embedded_sidecar(self) -> bool {
        matches!(self, Self::DesktopSidecar)
    }
}

/// PostgreSQL 18 连接池与多通道配置（规格书别名：`DbConfig`）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgPoolConfig {
    /// 主 OLTP 业务连接串（可指向 `PgBouncer transaction` 池或直连 PG 18）。
    pub database_url: String,
    /// 可选直连/Session 模式连接串，用于启动迁移与维护会话级咨询锁；为空时回退 `database_url`。
    pub direct_url: Option<String>,
    /// 可选专用 `LISTEN/NOTIFY` 连接串；为空时优先回退 `direct_url`，再回退 `database_url`。
    pub listen_url: Option<String>,
    /// 部署档位（服务端 / 桌面 Sidecar）。
    pub profile: DbConnectProfile,
    /// 主业务连接池最大连接数。
    pub max_connections: u32,
    /// 主业务连接池最小预热连接数。
    pub min_connections: u32,
    /// 直连管理池最大连接数（仅在 `direct_url` 独立配置时生效）。
    pub direct_max_connections: u32,
    /// 获取连接超时（毫秒）。
    pub acquire_timeout_ms: u64,
    /// 空闲连接回收超时（秒）。
    pub idle_timeout_secs: u64,
    /// 单连接最大存活时长（秒）。
    pub max_lifetime_secs: u64,
    /// 每连接 Prepared Statement 缓存容量（对齐 PgBouncer `max_prepared_statements = 256`）。
    pub statement_cache_capacity: usize,
    /// PostgreSQL `application_name` 标识。
    pub application_name: String,
}

/// 规格书 §2.1 统一命名别名。
pub type DbConfig = PgPoolConfig;

impl PgPoolConfig {
    pub const DEFAULT_DIRECT_MAX_CONNECTIONS: u32 = 4;
    pub const DEFAULT_ACQUIRE_TIMEOUT_MS: u64 = 10_000;
    pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;
    pub const DEFAULT_MAX_LIFETIME_SECS: u64 = 1_800;
    pub const DEFAULT_STATEMENT_CACHE_CAPACITY: usize = 256;

    /// 构造服务端档位配置。
    pub fn server(database_url: impl Into<String>) -> Self {
        Self::for_profile(database_url, DbConnectProfile::Server)
    }

    /// 构造桌面端嵌入式 PG 18 Sidecar 档位配置。
    pub fn desktop_sidecar(database_url: impl Into<String>) -> Self {
        Self::for_profile(database_url, DbConnectProfile::DesktopSidecar)
    }

    pub fn for_profile(database_url: impl Into<String>, profile: DbConnectProfile) -> Self {
        Self {
            database_url: database_url.into().trim().to_owned(),
            direct_url: None,
            listen_url: None,
            profile,
            max_connections: profile.default_max_connections(),
            min_connections: profile.default_min_connections(),
            direct_max_connections: Self::DEFAULT_DIRECT_MAX_CONNECTIONS,
            acquire_timeout_ms: Self::DEFAULT_ACQUIRE_TIMEOUT_MS,
            idle_timeout_secs: Self::DEFAULT_IDLE_TIMEOUT_SECS,
            max_lifetime_secs: Self::DEFAULT_MAX_LIFETIME_SECS,
            statement_cache_capacity: Self::DEFAULT_STATEMENT_CACHE_CAPACITY,
            application_name: "stravia".to_owned(),
        }
    }

    pub fn with_direct_url(mut self, url: impl Into<String>) -> Self {
        self.direct_url = normalize_optional_url(Some(url.into()));
        self
    }

    pub fn with_listen_url(mut self, url: impl Into<String>) -> Self {
        self.listen_url = normalize_optional_url(Some(url.into()));
        self
    }

    pub fn with_max_connections(mut self, max: u32) -> Self {
        self.max_connections = max;
        if self.min_connections > max {
            self.min_connections = max;
        }
        self
    }

    pub fn with_application_name(mut self, name: impl Into<String>) -> Self {
        self.application_name = name.into();
        self
    }

    /// 规范化后的主连接串（去除首尾空白）。
    pub fn effective_database_url(&self) -> &str {
        self.database_url.trim()
    }

    /// 实际用于迁移、咨询锁与维护操作的直连 URL（未配置时回退 `database_url`）。
    pub fn effective_direct_url(&self) -> &str {
        trimmed_non_empty(self.direct_url.as_deref()).unwrap_or_else(|| self.database_url.trim())
    }

    /// 实际用于 `PgNotifyHub` (`LISTEN/NOTIFY`) 的连接 URL：
    /// `listen_url` -> `direct_url` -> `database_url` 逐级回退。
    pub fn effective_listen_url(&self) -> &str {
        trimmed_non_empty(self.listen_url.as_deref())
            .or_else(|| trimmed_non_empty(self.direct_url.as_deref()))
            .unwrap_or_else(|| self.database_url.trim())
    }

    /// 是否启用了独立于 `database_url` 的直连通道。
    pub fn has_dedicated_direct_url(&self) -> bool {
        trimmed_non_empty(self.direct_url.as_deref())
            .is_some_and(|direct| direct != self.database_url.trim())
    }

    /// 是否启用了独立于 `database_url` 的监听通道（显式 `listen_url` 或经 `direct_url` 分流）。
    pub fn has_dedicated_listen_url(&self) -> bool {
        self.effective_listen_url().trim() != self.database_url.trim()
    }

    pub fn acquire_timeout(&self) -> Duration {
        Duration::from_millis(self.acquire_timeout_ms)
    }

    pub fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.idle_timeout_secs)
    }

    pub fn max_lifetime(&self) -> Duration {
        Duration::from_secs(self.max_lifetime_secs)
    }

    /// 校验配置合法性，确保所有非空连接串均为合法 PostgreSQL URL 且连接池界限合理。
    pub fn validate(&self) -> Result<(), DbError> {
        validate_pg_url("database_url", &self.database_url)?;
        if let Some(url) = trimmed_non_empty(self.direct_url.as_deref()) {
            validate_pg_url("direct_url", url)?;
        }
        if let Some(url) = trimmed_non_empty(self.listen_url.as_deref()) {
            validate_pg_url("listen_url", url)?;
        }
        if self.max_connections == 0 {
            return Err(DbError::Connection(
                "max_connections must be greater than 0".to_owned(),
            ));
        }
        if self.min_connections > self.max_connections {
            return Err(DbError::Connection(
                "min_connections must not exceed max_connections".to_owned(),
            ));
        }
        if self.direct_max_connections == 0 {
            return Err(DbError::Connection(
                "direct_max_connections must be greater than 0".to_owned(),
            ));
        }
        if self.acquire_timeout_ms == 0 {
            return Err(DbError::Connection(
                "acquire_timeout_ms must be greater than 0".to_owned(),
            ));
        }
        Ok(())
    }
}

/// 脱敏版 `Debug`，避免在日志或错误上下文中泄露数据库密码。
impl fmt::Debug for PgPoolConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgPoolConfig")
            .field("database_url", &redact_url(&self.database_url))
            .field("direct_url", &self.direct_url.as_deref().map(redact_url))
            .field("listen_url", &self.listen_url.as_deref().map(redact_url))
            .field("profile", &self.profile)
            .field("max_connections", &self.max_connections)
            .field("min_connections", &self.min_connections)
            .field("direct_max_connections", &self.direct_max_connections)
            .field("acquire_timeout_ms", &self.acquire_timeout_ms)
            .field("statement_cache_capacity", &self.statement_cache_capacity)
            .field("application_name", &self.application_name)
            .finish()
    }
}

fn trimmed_non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn normalize_optional_url(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

pub(crate) fn validate_pg_url(field: &str, raw: &str) -> Result<(), DbError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DbError::Connection(format!("{field} must not be empty")));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|err| DbError::Connection(format!("invalid {field}: {err}")))?;
    if !matches!(parsed.scheme(), "postgres" | "postgresql") {
        return Err(DbError::Connection(format!(
            "{field} must use postgres:// or postgresql:// scheme, got '{}'",
            parsed.scheme()
        )));
    }
    Ok(())
}

/// 隐藏 URL 中的密码与敏感查询参数（`password` / `sslpassword` 等），用于安全日志与 `Debug` 输出。
pub(crate) fn redact_url(raw: &str) -> String {
    match Url::parse(raw.trim()) {
        Ok(mut url) => {
            if url.password().is_some() {
                let _ = url.set_password(Some("***"));
            }
            if url.query().is_some() {
                let pairs: Vec<(String, String)> = url
                    .query_pairs()
                    .map(|(k, v)| {
                        let key_lower = k.to_ascii_lowercase();
                        if matches!(
                            key_lower.as_str(),
                            "password" | "sslpassword" | "pass" | "pgpassword"
                        ) {
                            (k.into_owned(), "***".to_owned())
                        } else {
                            (k.into_owned(), v.into_owned())
                        }
                    })
                    .collect();
                let mut qp = url.query_pairs_mut();
                qp.clear();
                for (k, v) in pairs {
                    qp.append_pair(&k, &v);
                }
            }
            url.to_string()
        }
        Err(_) => "<invalid-url>".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_and_listen_urls_fallback_and_route_independently() {
        let base = "postgresql://user:secret@127.0.0.1:6432/stravia";
        let cfg = PgPoolConfig::server(base);
        assert_eq!(cfg.effective_direct_url(), base);
        assert_eq!(cfg.effective_listen_url(), base);
        assert!(!cfg.has_dedicated_direct_url());
        assert!(!cfg.has_dedicated_listen_url());
        assert!(cfg.validate().is_ok());

        let with_direct = cfg
            .clone()
            .with_direct_url("postgresql://user:secret@127.0.0.1:5432/stravia");
        assert_eq!(
            with_direct.effective_direct_url(),
            "postgresql://user:secret@127.0.0.1:5432/stravia"
        );
        // 未显式配置 listen_url 时优先回退 direct_url（绕过 PgBouncer transaction 池）
        assert_eq!(
            with_direct.effective_listen_url(),
            "postgresql://user:secret@127.0.0.1:5432/stravia"
        );
        assert!(with_direct.has_dedicated_direct_url());
        assert!(with_direct.has_dedicated_listen_url());

        let with_both =
            with_direct.with_listen_url("postgresql://user:secret@127.0.0.1:5433/stravia");
        assert_eq!(
            with_both.effective_direct_url(),
            "postgresql://user:secret@127.0.0.1:5432/stravia"
        );
        assert_eq!(
            with_both.effective_listen_url(),
            "postgresql://user:secret@127.0.0.1:5433/stravia"
        );
        assert!(with_both.validate().is_ok());

        // 确认 Debug 输出不泄露口令原文
        let dbg = format!("{with_both:?}");
        assert!(!dbg.contains("secret"));
        assert!(dbg.contains("***"));
    }

    #[test]
    fn blank_optional_urls_fallback_to_database_url() {
        let base = "postgres://127.0.0.1:5432/stravia";
        let mut cfg = PgPoolConfig::desktop_sidecar(base);
        cfg.direct_url = Some("   ".into());
        cfg.listen_url = Some(String::new());
        assert_eq!(cfg.effective_direct_url(), base);
        assert_eq!(cfg.effective_listen_url(), base);
        assert!(!cfg.has_dedicated_direct_url());
        assert!(!cfg.has_dedicated_listen_url());
        assert_eq!(cfg.max_connections, 8);
    }

    #[test]
    fn rejects_non_postgres_scheme() {
        let cfg = PgPoolConfig::server("sqlite:///tmp/test.db");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn redact_url_masks_authority_and_query_credential_parameters() {
        let cases = [
            (
                "postgresql://user@127.0.0.1:5432/stravia?password=mysecret&connect_timeout=5",
                "mysecret",
            ),
            (
                "postgresql://user:authpass@127.0.0.1:5432/stravia?PASSWORD=qpass&sslpassword=keypass",
                "qpass",
            ),
            (
                "postgres://user@127.0.0.1:5432/stravia?password=p%40ss%26word&application_name=app",
                "p%40ss%26word",
            ),
        ];
        for (raw, secret) in cases {
            let redacted = redact_url(raw);
            assert!(
                !redacted.contains(secret),
                "redacted URL leaked secret '{secret}': {redacted}"
            );
            assert!(
                !redacted.contains("authpass") && !redacted.contains("keypass"),
                "redacted URL leaked secondary secret: {redacted}"
            );
            assert!(redacted.contains("***") || redacted.contains("%2A%2A%2A"));
        }
        assert!(
            redact_url("postgresql://user@127.0.0.1:5432/stravia?password=x&connect_timeout=5")
                .contains("connect_timeout=5")
        );
        assert_eq!(redact_url("not a url password=leak"), "<invalid-url>");
    }

    #[test]
    fn trims_database_url_consistently() {
        let cfg = PgPoolConfig::server("  postgresql://127.0.0.1:5432/stravia  ");
        assert_eq!(
            cfg.effective_database_url(),
            "postgresql://127.0.0.1:5432/stravia"
        );
        assert_eq!(
            cfg.effective_direct_url(),
            "postgresql://127.0.0.1:5432/stravia"
        );
        assert_eq!(
            cfg.effective_listen_url(),
            "postgresql://127.0.0.1:5432/stravia"
        );
        assert!(cfg.validate().is_ok());
    }
}
