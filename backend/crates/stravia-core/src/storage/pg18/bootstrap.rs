use super::*;

impl Pg18DomainStore {
    /// 显式在直连池引导；健康检查仅探测主池，不触发迁移。
    pub async fn bootstrap(&self) -> anyhow::Result<()> {
        stravia_db::apply_ce_baseline(&self.pool).await?;
        anyhow::ensure!(
            self.health().await?.schema_compatible,
            "incompatible PG 18 primary schema"
        );
        Ok(())
    }
}

#[async_trait]
impl StorageBootstrap for Pg18DomainStore {
    fn persistence_backend(&self) -> anyhow::Result<Option<crate::storage::PersistenceBackend>> {
        Ok(Some(crate::storage::PersistenceBackend::pg18(self.clone())))
    }

    async fn health(&self) -> anyhow::Result<StorageHealth> {
        let mut status = StorageHealth {
            backend: StorageBackend::Postgres,
            can_connect: false,
            schema_compatible: false,
            writable: false,
        };
        let mut conn = match self.pool.primary().acquire().await {
            Ok(conn) => conn,
            Err(err) => {
                tracing::warn!(error = %map_sqlx_error(err), "PG 18 unavailable");
                return Ok(status);
            }
        };
        status.can_connect = true;
        let (compatible, writable): (bool, bool) = sqlx::query_as(
            "SELECT current_setting('server_version_num')::int >= 180000
              AND to_regclass('_stravia_migrations') IS NOT NULL
              AND to_regclass('instance_window_minute_buckets') IS NOT NULL
              AND to_regclass('instance_window_state') IS NOT NULL
              AND to_regclass('instance_window_shard_state') IS NOT NULL
              AND to_regclass('instance_window_counts') IS NOT NULL
              AND to_regclass('idx_projects_single_default') IS NOT NULL
              AND to_regclass('uq_api_keys_token') IS NOT NULL
              AND to_regclass('admin_sessions') IS NOT NULL
              AND to_regclass('provider_oauth_credentials') IS NOT NULL
              AND to_regclass('provider_allowance_latest') IS NOT NULL
              AND to_regclass('provider_allowance_samples_v2') IS NOT NULL
              AND to_regclass('provider_allowance_reset_requests') IS NOT NULL
              AND to_regclass('provider_allowance_reset_baselines') IS NOT NULL
              AND to_regclass('spend_ledgers') IS NOT NULL
              AND to_regclass('settings') IS NOT NULL,
              NOT pg_is_in_recovery() AND NOT current_setting('transaction_read_only')::boolean",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(map_sqlx_error)?;
        // 未配置独立直连池时两条通道共享容量，先归还业务连接。
        drop(conn);
        status.writable = writable;
        if compatible {
            status.schema_compatible = self.pool.check_ce_migrations_applied().await?;
        }
        Ok(status)
    }
}
