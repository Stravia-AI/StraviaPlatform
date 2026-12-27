//! 宿主共用的数据目录、子进程托管和离线升级接口。
pub mod data_paths;
mod process_tree;
pub use process_tree::ManagedProcessTree;

/// SQLite 历史校验及含业务转换的迁移由宿主提供，不能用裸 SQL 脚本代替。
#[cfg(feature = "sqlite-upgrade")]
#[async_trait::async_trait]
pub trait SqliteUpgrade: Send + Sync {
    async fn check_history(&self, db: &mut sqlx::SqliteConnection<'_>) -> anyhow::Result<()>;

    async fn migrate_copy(
        &self,
        pool: &sqlx::SqlitePool,
        baseline: &sqlx::migrate::Migrator,
        progress: tokio::sync::mpsc::UnboundedSender<(u64, Option<u64>, &'static str)>,
    ) -> anyhow::Result<()>;
}
