#![cfg(feature = "test-harness")]

use sqlx_pg as sqlx;
use stravia_db::{
    DbPool, PgPoolConfig, apply_ce_baseline, ce_baseline_sha256, test_harness::TemplateDb,
};

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_baseline_resolves_extensions_outside_search_path()
-> Result<(), Box<dyn std::error::Error>> {
    let db = TemplateDb::shared(&[]).await?.clone_isolated().await?;
    let public = apply_ce_baseline(db.pool()).await?;
    assert!(!public.applied_now);
    assert_eq!(public.sha256, ce_baseline_sha256());
    for schema in ["stravia", "second"] {
        if schema == "second" {
            sqlx::raw_sql(
                "CREATE SCHEMA \"Shared Extensions\";
                ALTER EXTENSION pg_trgm SET SCHEMA \"Shared Extensions\";
                ALTER EXTENSION btree_gin SET SCHEMA \"Shared Extensions\";
                ALTER EXTENSION btree_gist SET SCHEMA \"Shared Extensions\";",
            )
            .execute(db.pool().primary())
            .await?;
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(db.pool().primary())
            .await?;
        let mut url = url::Url::parse(db.database_url())?;
        url.query_pairs_mut()
            .append_pair("options", &format!("-csearch_path={schema}"));
        let pool = DbPool::connect(PgPoolConfig::server(url.as_str())).await?;
        assert!(apply_ce_baseline(&pool).await?.applied_now);
        assert!(!apply_ce_baseline(&pool).await?.applied_now);
        let owner: String = sqlx::query_scalar("SELECT schemaname FROM pg_indexes WHERE schemaname=current_schema() AND tablename='model_changes' AND indexdef LIKE '%gin_trgm_ops%'")
            .fetch_one(pool.primary()).await?;
        assert_eq!(owner, schema);
        pool.close().await;
    }
    db.cleanup().await?;
    Ok(())
}
