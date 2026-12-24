use super::*;

#[derive(Clone)]
pub(super) struct SqliteSettingsStore {
    pub(super) pool: SqlitePool,
}

impl SqliteSettingsStore {
    async fn replace_batch(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        companions: &[(&str, Option<&str>)],
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_write().await?;
        let query = match expected {
            Some(old) => sqlx::query(
                "UPDATE settings SET value = ?, updated_at = datetime('now') WHERE name = ? AND value = ?",
            )
            .bind(value)
            .bind(key)
            .bind(old),
            None => sqlx::query(
                "INSERT INTO settings (name, value) VALUES (?, ?) ON CONFLICT(name) DO NOTHING",
            )
            .bind(key)
            .bind(value),
        };
        let matched = query.execute(&mut *tx).await?.rows_affected() == 1;
        if matched {
            for &(name, next) in companions {
                match next {
                    Some(data) => sqlx::query(
                        "INSERT INTO settings (name, value) VALUES (?, ?) ON CONFLICT(name) \
                     DO UPDATE SET value = excluded.value, updated_at = datetime('now')",
                    )
                    .bind(name)
                    .bind(data),
                    None => sqlx::query("DELETE FROM settings WHERE name = ?").bind(name),
                }
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(matched)
    }
}

#[async_trait]
impl SettingsStore for SqliteSettingsStore {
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
        let mut connection = self.pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO settings (name, value) VALUES (?, ?) ON CONFLICT(name) DO NOTHING",
        )
        .bind(key)
        .bind(value)
        .execute(&mut *connection)
        .await?;
        let stored = sqlx::query_scalar("SELECT value FROM settings WHERE name = ?")
            .bind(key)
            .fetch_one(&mut *connection)
            .await?;
        connection.commit().await?;
        Ok(stored)
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as("SELECT value FROM settings WHERE name = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.0))
    }

    async fn set(&self, key: &str, value: &str) -> anyhow::Result<()> {
        let mut connection = self.pool.begin_write().await?;
        sqlx::query(
    "INSERT INTO settings (name, value, updated_at) VALUES (?, ?, datetime('now')) ON CONFLICT(name) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
            )
            .bind(key)
            .bind(value)
            .execute(&mut *connection)
            .await?;
        connection.commit().await?;
        Ok(())
    }

    async fn increment_u64(&self, key: &str) -> anyhow::Result<u64> {
        let mut connection = self.pool.begin_write().await?;
        let next: i64 = sqlx::query_scalar(
            "INSERT INTO settings (name, value, updated_at) VALUES (?, '1', datetime('now')) \
             ON CONFLICT(name) DO UPDATE SET \
             value = CAST(COALESCE(CAST(settings.value AS INTEGER), 0) + 1 AS TEXT), \
             updated_at = excluded.updated_at \
             RETURNING CAST(value AS INTEGER)",
        )
        .bind(key)
        .fetch_one(&mut *connection)
        .await?;
        connection.commit().await?;
        Ok(next.max(0) as u64)
    }
}
