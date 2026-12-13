use std::path::Path;

/// Seed only a fresh ordinary fixture. Tests of first startup, migration, or
/// restart call Gateway::new directly and exercise its real initialization.
pub(crate) async fn seed_database(data_dir: &Path) -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    stravia_core::test_support::seed_sqlite_database(data_dir).await
}
