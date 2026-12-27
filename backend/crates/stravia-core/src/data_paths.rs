pub use stravia_host::data_paths::*;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn legacy_database_is_not_replaced_with_an_empty_layout() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("gateway.db");
        fs::write(&database, b"existing database")?;
        let paths = DataPaths::new(root.path());
        assert!(paths.prepare().is_err());
        assert_eq!(fs::read(database)?, b"existing database");
        assert!(!paths.database_dir().exists());
        Ok(())
    }

    #[test]
    fn instance_lock_is_exclusive_and_released_on_drop() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = DataPaths::new(root.path());
        let lock = paths.lock()?;
        assert!(paths.lock().is_err());
        drop(lock);
        let _lock = paths.lock()?;
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_reopens_persisted_data_after_moving_root() -> anyhow::Result<()> {
        let parent = tempfile::tempdir()?;
        let source = parent.path().join("source");
        let target = parent.path().join("数据 moved");
        let pool = crate::db::init_pool(&source).await?;
        let mut tx = pool.begin_write().await?;
        sqlx::query("CREATE TABLE saved (value TEXT NOT NULL)")
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO saved VALUES ('retained')")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        pool.close().await;
        fs::rename(&source, &target)?;
        let pool = crate::db::init_pool(&target).await?;
        let value: String = sqlx::query_scalar("SELECT value FROM saved")
            .fetch_one(&pool)
            .await?;
        assert_eq!(value, "retained");
        assert!(!source.exists());
        pool.close().await;
        Ok(())
    }
}
