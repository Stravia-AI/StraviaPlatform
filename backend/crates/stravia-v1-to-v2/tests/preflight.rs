use anyhow::Result;
use serde_json::json;
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use std::sync::atomic::AtomicBool;
use stravia_core::migrations::{V1SqliteUpgrade, run_sqlite_migrator};
use stravia_db::test_harness::LocalPg18Cluster;
use stravia_v1_to_v2::{
    MigrationError, MigrationSource, Progress, migrate_and_verify, verify_only,
};

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn sqlite_preflight_redacts_values_and_identifies_rows() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let clean = temp.path().join("clean.db");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&clean)
            .create_if_missing(true),
    )
    .await?;
    run_sqlite_migrator(
        &pool,
        &sqlx::migrate!("../stravia-core/migrations/sqlite"),
        None,
    )
    .await?;
    // 合法的反斜杠文本不等于 JSON 中编码的 NUL。
    sqlx::query(r#"UPDATE projects SET feature_overrides_json='{"text":"\\u0000"}'"#)
        .execute(&pool)
        .await?;
    pool.close().await;
    let target = LocalPg18Cluster::start()?;
    let pg = sqlx::PgPool::connect(target.admin_url()).await?;
    sqlx::raw_sql("CREATE SCHEMA \"Stravia V2\"; CREATE TABLE public.settings(name text,value text); INSERT INTO public.settings VALUES ('sentinel','unchanged')").execute(&pg).await?;
    // PostgreSQL 启动选项以反斜杠转义空格，双引号保留标识符大小写。
    let url = format!(
        "{}&options=-csearch_path%3D%22Stravia%5C%20V2%22",
        target.admin_url()
    );
    let cancelled = AtomicBool::new(false);
    let failed = migrate_and_verify(
        MigrationSource::Sqlite(&clean, &V1SqliteUpgrade),
        &url,
        &mut Progress::new(&cancelled, |p| {
            if p.stage == stravia_v1_to_v2::MigrationStage::Import && p.completed > 0 {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
            }
        }),
    )
    .await;
    assert!(
        matches!(failed, Err(MigrationError::Cancelled)),
        "{failed:?}"
    );
    assert!(sqlx::query_scalar::<_,bool>("SELECT NOT EXISTS(SELECT FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='Stravia V2')").fetch_one(&pg).await?);
    let stop = AtomicBool::new(false);
    let mut progress = Progress::new(&stop, |_| {});
    migrate_and_verify(
        MigrationSource::Sqlite(&clean, &V1SqliteUpgrade),
        &url,
        &mut progress,
    )
    .await?;
    // 同一集群、同一日，无历史分区的干净基线与实际发布结果应有完全相同的关系集合。
    sqlx::query("CREATE SCHEMA reference_ce")
        .execute(&pg)
        .await?;
    let reference = stravia_db::DbPool::connect(stravia_db::PgPoolConfig::server(format!(
        "{}&options=-csearch_path%3Dreference_ce",
        target.admin_url()
    )))
    .await?;
    stravia_db::apply_ce_baseline(&reference).await?;
    let catalog = |schema: &'static str| {
        sqlx::query_scalar::<_,String>("SELECT 'table:'||tablename FROM pg_tables WHERE schemaname=$1 UNION ALL SELECT 'view:'||viewname FROM pg_views WHERE schemaname=$1 ORDER BY 1").bind(schema).fetch_all(&pg)
    };
    assert_eq!(catalog("Stravia V2").await?, catalog("reference_ce").await?);
    reference.close().await;
    let path = temp.path().join("dirty.db");
    for (sql, table, column, kind) in [
        (
            r#"INSERT INTO history_markers(reference,principal,kind,activity,tool_id,call_payload,execution_state,execution_deadline,created_at,updated_at) VALUES ('m','p','platform','test','tool','{"secret":"\u0000"}','completed',1,2,3)"#,
            "history_markers",
            "call_payload",
            "json_nul",
        ),
        (
            r#"INSERT INTO history_markers(reference,principal,kind,activity,tool_id,call_payload,execution_state,execution_deadline,created_at,updated_at) VALUES ('m','p','platform','test','tool','{','completed',1,2,3)"#,
            "history_markers",
            "call_payload",
            "invalid_jsonb",
        ),
        (
            "INSERT INTO settings VALUES ('a','private-marker'||char(0),'now')",
            "settings",
            "value",
            "nul",
        ),
        (
            "INSERT INTO settings VALUES ('a',CAST(x'80' AS TEXT),'now')",
            "settings",
            "value",
            "invalid_utf8",
        ),
        (
            r#"UPDATE projects SET feature_overrides_json='{"private-marker":"\u0000"}'"#,
            "projects",
            "feature_overrides_json",
            "json_nul",
        ),
        (
            "INSERT INTO settings VALUES ('a','private-marker',NULL)",
            "settings",
            "updated_at",
            "not_null",
        ),
        (
            "INSERT INTO providers(id,name,protocol,base_url,api_key,priority) VALUES ('a','n','','','private-marker',NULL)",
            "providers",
            "priority",
            "not_null",
        ),
        (
            "INSERT INTO models(id,model_id,priority) VALUES ('a','m',NULL)",
            "models",
            "priority",
            "not_null",
        ),
        (
            "INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('a','n','','','private-marker'); INSERT INTO provider_oauth_credentials(provider_id,connection_id,created_at) VALUES ('a','c',NULL)",
            "provider_oauth_credentials",
            "created_at",
            "not_null",
        ),
        (
            "INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('a','n','','','private-marker'); INSERT INTO provider_oauth_credentials(provider_id,connection_id,updated_at) VALUES ('a','c',NULL)",
            "provider_oauth_credentials",
            "updated_at",
            "not_null",
        ),
        (
            "INSERT INTO api_keys(id,name,token) VALUES ('a',' N','private-marker'),('b','n ','other')",
            "api_keys",
            "name",
            "duplicate_name",
        ),
        (
            "INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('a',' N','','','private-marker'),('b','n ','','','')",
            "providers",
            "name",
            "duplicate_name",
        ),
        (
            "INSERT INTO web_providers(id,name,kind) VALUES ('a',' N','k'),('b','n ','k')",
            "web_providers",
            "name",
            "duplicate_name",
        ),
        (
            "INSERT INTO credential_custom_rules VALUES ('a',' N','private-marker',1,'{}',0,0,NULL),('b','n ','',1,'{}',0,0,NULL)",
            "credential_custom_rules",
            "name",
            "duplicate_name",
        ),
        (
            "INSERT INTO credential_custom_rules VALUES ('a',' N','private-marker',1,'{}',0,0,'default'),('b','n ','',1,'{}',0,0,'default')",
            "credential_custom_rules",
            "name",
            "duplicate_name",
        ),
    ] {
        std::fs::copy(&clean, &path)?;
        let pool = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path)).await?;
        sqlx::raw_sql(sql).execute(&pool).await?;
        pool.close().await;
        let error = verify_only(
            MigrationSource::Sqlite(&path, &V1SqliteUpgrade),
            &url,
            &mut progress,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, MigrationError::DirtyData { .. }),
            "{table}.{column}: {error}"
        );
        let report = json!(error.report());
        assert!(!report.to_string().contains("private-marker"));
        assert_eq!(report["table"], table);
        assert_eq!(report["column"], column);
        assert_eq!(report["category"], kind);
        match kind {
            "duplicate_name" => assert_eq!(report["groups"], json!([["a", "b"]])),
            "not_null" => {
                assert_eq!(report["ids"], json!(["a"]));
                assert_eq!(report["invalid_rows"], 1);
            }
            _ => assert!(report["rowid"].is_i64()),
        }
    }
    verify_only(
        MigrationSource::Sqlite(&clean, &V1SqliteUpgrade),
        &url,
        &mut progress,
    )
    .await?;
    assert!(matches!(
        migrate_and_verify(
            MigrationSource::Sqlite(&clean, &V1SqliteUpgrade),
            &url,
            &mut progress
        )
        .await,
        Err(MigrationError::TargetNotEmpty)
    ));
    assert!(sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM public.settings WHERE name='sentinel' AND value='unchanged') AND NOT EXISTS(SELECT FROM \"Stravia V2\".settings WHERE name='sentinel')").fetch_one(&pg).await?);
    pg.close().await;
    Ok(())
}
