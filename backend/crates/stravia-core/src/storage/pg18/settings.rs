use super::*;

impl Pg18DomainStore {
    async fn replace_batch(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        companions: &[(&str, Option<&str>)],
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let query = match expected {
            Some(old) => sqlx::query(
                "UPDATE settings SET value = $1, updated_at = CURRENT_TIMESTAMP WHERE name = $2 AND value = $3",
            )
            .bind(value)
            .bind(key)
            .bind(old),
            None => sqlx::query(
                "INSERT INTO settings (name, value) VALUES ($1, $2) ON CONFLICT(name) DO NOTHING",
            )
            .bind(key)
            .bind(value),
        };
        let matched = query
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?
            .rows_affected()
            == 1;
        if matched {
            for &(name, next) in companions {
                match next {
                    Some(data) => sqlx::query(
                        "INSERT INTO settings (name, value) VALUES ($1, $2) ON CONFLICT(name) \
                     DO UPDATE SET value = EXCLUDED.value, updated_at = CURRENT_TIMESTAMP",
                    )
                    .bind(name)
                    .bind(data),
                    None => sqlx::query("DELETE FROM settings WHERE name = $1").bind(name),
                }
                .execute(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
            }
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(matched)
    }
}

#[async_trait]
impl SettingsStore for Pg18DomainStore {
    async fn compare_and_set(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        companion: Option<(&str, Option<&str>)>,
    ) -> anyhow::Result<bool> {
        self.replace_batch(key, expected, value, companion.as_slice())
            .await
    }
    async fn publish_revision(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        changes: &[(&str, &str)],
    ) -> anyhow::Result<bool> {
        let companions: Vec<_> = changes.iter().map(|&(k, v)| (k, Some(v))).collect();
        self.replace_batch(key, expected, value, &companions).await
    }
    async fn get_or_insert(&self, key: &str, value: &str) -> anyhow::Result<String> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query(
            "INSERT INTO settings (name, value) VALUES ($1, $2) ON CONFLICT(name) DO NOTHING",
        )
        .bind(key)
        .bind(value)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let stored = sqlx::query_scalar("SELECT value FROM settings WHERE name = $1")
            .bind(key)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(stored)
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as("SELECT value FROM settings WHERE name = $1")
            .bind(key)
            .fetch_optional(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?;
        Ok(row.map(|r| r.0))
    }

    async fn set(&self, key: &str, value: &str) -> anyhow::Result<()> {
        sqlx::query(
    "INSERT INTO settings (name, value, updated_at) VALUES ($1, $2, CURRENT_TIMESTAMP) ON CONFLICT(name) DO UPDATE SET value=EXCLUDED.value, updated_at=EXCLUDED.updated_at RETURNING CASE WHEN name = $3 THEN pg_notify($3, '') END",
            )
            .bind(key)
            .bind(value)
            .bind(crate::storage::CONFIG_EPOCH_KEY)
            .execute(self.pool.primary())
            .await.map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn increment_u64(&self, key: &str) -> anyhow::Result<u64> {
        let next: i64 = sqlx::query_scalar(
            "INSERT INTO settings (name, value, updated_at) VALUES ($1, '1', CURRENT_TIMESTAMP) \
             ON CONFLICT(name) DO UPDATE SET \
             value = (CASE WHEN settings.value ~ '^[0-9]+$' THEN settings.value::bigint ELSE 0 END + 1)::text, \
             updated_at = EXCLUDED.updated_at \
             RETURNING value::bigint, CASE WHEN name = $2 THEN pg_notify($2, '') END",
        )
        .bind(key)
        .bind(crate::storage::CONFIG_EPOCH_KEY)
        .fetch_one(self.pool.primary())
        .await.map_err(map_sqlx_error)?;
        Ok(next.max(0) as u64)
    }
}
