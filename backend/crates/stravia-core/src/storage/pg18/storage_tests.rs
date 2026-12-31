use super::{Pg18DomainStore, Storage};
use crate::{
    db::models::{StatsFilter, StatsWindow, UpdateUserSpend},
    plugin::store::InstalledPlugin,
    pricing::CostBasis,
    storage::{
        cli_grants::{CliGrant, CliIssue, CliOwner},
        traits::{NewProviderCostPlan, UserSpendChange},
    },
};
use anyhow::{Context, Result};
use stravia_core_test_support::Pg18V2TestDb;
use stravia_runtime_contract::{Principal, db::DbError};

fn assert_storage(_: &Pg18DomainStore)
where
    Pg18DomainStore: Storage,
{
}

async fn fixture() -> Result<(Pg18V2TestDb, Pg18DomainStore)> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    assert_storage(&store);
    sqlx::query("INSERT INTO providers(id,name,vendor,protocol,base_url,api_key) VALUES ('p','P','sample','openai','https://example.invalid','')").execute(db.pool().primary()).await?;
    Ok((db, store))
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_outbound_proxy_default_and_custom_upgrade() -> Result<()> {
    use crate::outbound_proxy::{OutboundProxySettings, SETTINGS_KEY};

    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let settings = store.settings();
    let seed = settings.get(SETTINGS_KEY).await?.context("missing seed")?;
    assert_eq!(
        OutboundProxySettings::from_setting(Some(&seed))?,
        OutboundProxySettings::default()
    );

    let custom = r#"{"proxies":[{"id":"p1","name":"Edge","url":"http://127.0.0.1:8888"}]}"#;
    settings.set(SETTINGS_KEY, custom).await?;
    // 在隔离库中模拟已保存自定义代理的 0003 库，确保真正重跑 0004。
    let removed = sqlx::query("DELETE FROM _stravia_migrations WHERE version = 4")
        .execute(db.pool().primary())
        .await?;
    assert_eq!(removed.rows_affected(), 1);
    stravia_db::apply_ce_baseline(db.pool()).await?;
    assert_eq!(settings.get(SETTINGS_KEY).await?.as_deref(), Some(custom));
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_allowance_snapshot_roundtrip() -> Result<()> {
    use super::provider_allowances::AllowanceSample;
    let (db, _) = fixture().await?;
    let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
    let now = chrono::Utc::now().timestamp_millis();
    let sample = |key: &str, at: i64| AllowanceSample {
        id: format!("{key}-{at}"),
        provider_id: "p".into(),
        allowance_key: key.into(),
        sampled_at: at,
        used_value: None,
        remaining_value: None,
        limit_value: None,
        used_percent: Some(25.),
        amount_unit: None,
        currency: None,
        reset_at: Some(now + 86400000),
    };
    AllowanceSample::record(&pool, vec![sample("account", now), sample("model", now)]).await?;
    assert_eq!(AllowanceSample::latest(&pool, "p", now).await?.len(), 2);
    assert!(
        AllowanceSample::latest(&pool, "p", now + 1)
            .await?
            .is_empty()
    );
    assert!(AllowanceSample::latest(&pool, "other", 0).await?.is_empty());
    AllowanceSample::record(&pool, vec![sample("account", now + 1)]).await?;
    assert_eq!(
        AllowanceSample::latest(&pool, "p", 0).await?,
        vec![sample("account", now + 1)]
    );
    assert_eq!(
        AllowanceSample::history(&pool, "p", "model", 0).await?,
        vec![sample("model", now)]
    );
    AllowanceSample::cleanup(&pool, now + 1).await?;
    assert!(
        AllowanceSample::history(&pool, "p", "model", 0)
            .await?
            .is_empty()
    );
    sqlx::query("DELETE FROM providers WHERE id='p'")
        .execute(&pool)
        .await?;
    assert!(AllowanceSample::latest(&pool, "p", 0).await?.is_empty());
    db.cleanup().await
}
#[tokio::test]
#[ignore = "pg18"]
async fn pg18_definition_synchronization() -> Result<()> {
    let (db, _) = fixture().await?;
    let registry = crate::agent::AgentDefinitionRegistry::postgres(sqlx::PgPool::from_native(
        db.pool().primary().clone(),
    ));
    let spec = stravia_media::media_definition();
    for _ in 0..2 {
        registry
            .synchronize(vec![spec.clone(), stravia_media::audio_definition()])
            .await?;
    }
    assert_eq!(
        registry.load_revision(&spec.id, spec.revision).await?.id,
        spec.id
    );
    let (config, rev, _) = registry.media_snapshot(&spec.id, None).await?;
    let next = registry
        .replace_media(&spec.id, rev, &config, None)
        .await?
        .context("revision lost")?;
    assert!(next > rev);
    assert!(
        registry
            .replace_media(&spec.id, rev, &config, None)
            .await?
            .is_none()
    );
    registry.patch_config(&spec.id, config).await?;
    assert!(registry.media_snapshot(&spec.id, None).await?.1 > next);
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_credential_roundtrip() -> Result<()> {
    use stravia_credential_protection::{
        CustomRuleInput, CustomRuleSpec, SqlCustomRuleStore,
        store::{DetectedSecret, MappingStore, SqlMappingStore},
    };
    let (db, _) = fixture().await?;
    let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
    let rules = SqlCustomRuleStore::postgres(pool.clone());
    let input = CustomRuleInput {
        name: "local rule".into(),
        description: String::new(),
        enabled: true,
        spec: CustomRuleSpec::Simple {
            text: "example marker".into(),
        },
    };
    let rule = rules.create(input.clone()).await?;
    assert_eq!(rules.list().await?[0].id, rule.id);
    let updated = rules.update(&rule.id, input).await?;
    assert!(
        rules
            .unchanged_enabled(&std::collections::HashMap::from([(
                rule.id.as_str(),
                updated.updated_at + 1
            )]))
            .await?
    );
    let mappings = SqlMappingStore::postgres(pool);
    let owner = Principal::new("owner");
    let detected = [DetectedSecret {
        secret: "example marker".into(),
        rule_ids: vec![rule.id.clone()],
    }];
    let reference = mappings.intern(&owner, &detected).await?.mappings[0]
        .reference
        .clone();
    assert!(mappings.intern(&owner, &detected).await?.created.is_empty());
    mappings.publish(&owner, &[reference]).await?;
    assert_eq!(
        mappings.active(&owner).await?[0].rule_ids.as_slice(),
        &[rule.id]
    );
    assert_eq!(
        mappings
            .sweep(
                chrono::Utc::now().timestamp_millis() + 86400000,
                std::time::Duration::from_secs(60)
            )
            .await?,
        1
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn injected_pg18_storage_supplies_gateway_domains() -> Result<()> {
    let (db, store) = fixture().await?;
    let runtime = crate::storage::PersistenceRuntime::new(std::sync::Arc::new(store)).await?;
    assert!(runtime.sqlite_pool().is_none());
    assert!(runtime.db().is_some());
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(runtime.postgres_pool().unwrap())
        .await?;
    assert_eq!(database, db.database_name());
    assert_eq!(
        database,
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(runtime.db().unwrap().primary())
            .await?
    );
    drop(runtime);
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn plugin_package_and_private_state() -> Result<()> {
    let (db, store) = fixture().await?;
    let plugins = store.vendor_plugins();
    let mut package = InstalledPlugin {
        vendor_id: "sample".into(),
        version: "1.0.0".into(),
        source: "local".into(),
        descriptor: "{}".into(),
        digest: "first".into(),
        revision: 1,
        data_epoch: 1,
        installed_at: 1,
        component: Default::default(),
        origin: None,
    };
    plugins.install(&package, None, &[]).await?;
    let first = plugins.get("sample").await?.context("installed")?;
    let bytes = b"exchange-complete\0\xff";
    plugins
        .write_private_state("sample", "p", 1, "1", bytes)
        .await?;
    assert_eq!(
        plugins.read_private_state("sample", "p").await?,
        Some(("1".into(), bytes.to_vec()))
    );
    package.version = "2.0.0".into();
    package.revision = first.revision + 1;
    let reset = crate::plugin::store::ProviderReset {
        impact: crate::plugin::store::DataReset {
            provider_id: "p".into(),
            options: true,
            credentials: false,
            models: false,
            private_state: true,
        },
        expected_vendor: "sample".into(),
        retained_adapter_credentials: "{}".into(),
        retained_options: "{}".into(),
    };
    plugins
        .install(&package, Some(first.revision), &[reset])
        .await?;
    assert!(plugins.read_private_state("sample", "p").await?.is_none());
    assert_eq!(plugins.recovery("p").await?, ["options"]);
    plugins.recovered("p", "options").await?;
    assert!(plugins.recovery("p").await?.is_empty());
    let second = plugins.list().await?.pop().context("updated")?;
    assert!(second.revision > first.revision);
    assert_eq!(second.version, "2.0.0");
    plugins.uninstall("sample", second.revision).await?;
    assert!(plugins.get("sample").await?.is_none());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn fingerprints_keep_results_across_config_cas() -> Result<()> {
    let (db, store) = fixture().await?;
    let fp = store.fingerprints();
    sqlx::query("INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES('p','m','manual','present','{}')").execute(db.pool().primary()).await?;
    sqlx::query("INSERT INTO provider_model_fingerprints(provider_id,model_id,updated_at,revision) VALUES('p','m',now(),0)").execute(db.pool().primary()).await?;
    let mut result = fp.get("p", "m").await?.context("fingerprint")?;
    result.last_scores_json = Some("[1]".into());
    result.last_checked_at_unix_ms = Some(1750000000123);
    fp.save_result(result.clone()).await?;
    let mut saved = fp.save(result.clone()).await?.context("first config")?;
    assert!(fp.save(result).await?.is_none());
    saved.top_k = 3;
    assert_eq!(fp.save(saved).await?.context("updated")?.revision, 2);
    let row = fp.list("p").await?.pop().context("listed")?;
    assert_eq!(row.last_scores_json.as_deref(), Some("[1]"));
    assert_eq!(row.last_checked_at_unix_ms, Some(1750000000123));
    assert_eq!(row.top_k, 3);
    sqlx::query("DELETE FROM provider_models WHERE provider_id='p'")
        .execute(db.pool().primary())
        .await?;
    assert!(fp.list("p").await?.is_empty());
    let missing = fp.save_result(row).await.expect_err("deleted model");
    assert!(matches!(
        missing.downcast_ref::<DbError>(),
        Some(DbError::ForeignKeyViolation { .. })
    ));
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn cli_exchange_rotate_and_revoke() -> Result<()> {
    let (db, store) = fixture().await?;
    let grants = store.cli_grants().context("grants")?;
    let owner = || CliOwner {
        auth_mode: "local",
        user_id: "u",
        revision: 1,
    };
    let grant = CliGrant {
        id: "g".into(),
        auth_mode: "local".into(),
        user_id: "u".into(),
        credential_revision: 1,
        default_project_id: "p".into(),
    };
    let mut issue = CliIssue {
        access_hash: "a".into(),
        refresh_hash: "r".into(),
        now: 5,
        access_expires: 10,
        idle_expires: 20,
    };
    grants
        .approve(&grant, "c", "proof", "redirect", 1, 6)
        .await?;
    assert!(
        grants
            .exchange("c", "wrong", "redirect", &issue)
            .await?
            .is_none()
    );
    assert!(
        grants
            .exchange("c", "proof", "redirect", &issue)
            .await?
            .is_some()
    );
    assert!(
        grants
            .exchange("c", "proof", "redirect", &issue)
            .await?
            .is_none()
    );
    grants.touch("a", 6, 21).await?;
    assert_eq!(
        grants.active("a", 6).await?.context("active")?.idle_expires,
        Some(21)
    );
    assert!(grants.active("a", 10).await?.is_none());
    assert!(grants.renewable("r", 10).await?.is_some());
    issue.access_hash = "b".into();
    issue.refresh_hash = "s".into();
    issue.now = 10;
    issue.access_expires = 15;
    assert!(grants.rotate("r", &issue).await?);
    assert!(!grants.rotate("r", &issue).await?);
    assert_eq!(
        grants.devices(owner(), 11, 15).await?[0].last_used_at,
        Some(6)
    );
    assert!(grants.revoke_device(owner(), "g", 11).await?);
    assert!(!grants.revoke("b", 11).await?);
    assert!(grants.active("b", 11).await?.is_none());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn transcript_round_trip() -> Result<()> {
    let (db, store) = fixture().await?;
    let audio = store.audio_transcript_derivatives();
    let key = Principal::new("k").continuation_key();
    let cli = Principal::cli("u".into(), "p".into()).continuation_key();
    for (principal, other, source, target) in
        [(&key, &cli, "src", "dst"), (&cli, &key, "audio", "text")]
    {
        sqlx::query("INSERT INTO artifacts(id,principal,mime_type,size,backend_key,state,expires_at) SELECT id,$1,'audio/wav',1,id,'ready',now()+interval '1 hour' FROM unnest(ARRAY[$2::text,$3::text]) AS id").bind(principal).bind(source).bind(target).execute(db.pool().primary()).await?;
        let input = stravia_worker::UpsertAudioTranscriptDerivative {
            principal: principal.clone(),
            source_artifact_id: source.into(),
            derivative_artifact_id: target.into(),
            stt_route_id: "r".into(),
            params_hash: "h".into(),
            audio_duration_ms: Some(123),
            created_at: 12345,
        };
        assert!(audio.insert_ignore(input.clone()).await?);
        assert!(!audio.insert_ignore(input.clone()).await?);
        assert_eq!(
            audio
                .find_derivative(principal, source, "r", "h")
                .await?
                .context("found")?
                .created_at,
            12345
        );
        assert_eq!(
            audio
                .find_latest_for_source(principal, source)
                .await?
                .context("latest")?
                .audio_duration_ms,
            Some(123)
        );
        assert!(audio.find_latest_for_source(other, source).await?.is_none());
        assert_eq!(audio.delete_by_artifact(target).await?, 1);
        assert!(audio.insert_ignore(input).await?);
        assert_eq!(audio.purge_principal(principal).await?, 1);
    }
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn missing_spend_owners_are_not_found() -> Result<()> {
    let (db, store) = fixture().await?;
    let money = store.money();
    let key = money
        .reset_api_key_spend("missing")
        .await
        .expect_err("missing key");
    let project = money
        .reset_project_spend("missing")
        .await
        .expect_err("missing project");
    assert_eq!(
        [key.to_string(), project.to_string()],
        ["api key not found: missing", "project not found: missing"]
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn currency_plans_and_ledger_resets() -> Result<()> {
    let (db, store) = fixture().await?;
    let pool = db.pool().primary();
    let money = store.money();
    sqlx::query("INSERT INTO projects(id,name,spend_limit_nanos) VALUES('proj','project',100)")
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO api_keys(id,name,token,project_id,spend_limit_nanos) VALUES('k','key',gen_random_uuid()::text,'proj',100)").execute(pool).await?;
    let user = money.user_spend("u").await?;
    money
        .change_user_spend(
            "u",
            UserSpendChange::Update(UpdateUserSpend {
                spend_limit: Some(Some("1".into())),
                spend_reset_policy: None,
            }),
            &user,
        )
        .await?;
    let currency = money.save_custom_currency("C", 2.into(), None).await?;
    money
        .save_custom_currency("C", 3.into(), Some(&currency))
        .await?;
    assert_eq!(
        money
            .custom_currency()
            .await?
            .context("currency")?
            .first_rate,
        2.into()
    );
    assert_eq!(
        money.user_spend("u").await?.spend_limit_nanos,
        Some(2_000_000_000)
    );
    sqlx::query("INSERT INTO spend_ledgers(owner_kind,owner_id,spent_custom_nanos) VALUES (1,'k',3),(2,'proj',4)").execute(pool).await?;
    assert_eq!(money.api_key_spend("k").await?.spent_custom_nanos, 3);
    assert_eq!(money.project_spend("proj").await?.spent_custom_nanos, 4);
    assert_eq!(money.reset_api_key_spend("k").await?.spent_custom_nanos, 0);
    assert!(money.reset_project_spend("proj").await?.reset_at.is_some());
    for basis in [CostBasis::Untracked, CostBasis::Usage] {
        let plan = money
            .append_provider_cost_plan(
                "p",
                NewProviderCostPlan {
                    basis,
                    period: None,
                    price: None,
                    currency: None,
                },
            )
            .await?;
        assert_eq!(money.current_provider_cost_plan("p").await?, Some(plan));
    }
    assert_eq!(money.all_provider_cost_plans().await?.len(), 2);
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn rollups_cover_global_filtered_and_project_queries() -> Result<()> {
    let (db, store) = fixture().await?;
    let stats = store.usage_stats();
    let all = StatsWindow {
        start_at: None,
        end_at: None,
    };
    // 新库只预建当前及后续 UTC 月分区；窗口与两张表共用同一个 UTC 日界。
    let start_secs: i64 =
        sqlx::query_scalar("SELECT extract(epoch FROM date_trunc('day', now(), 'UTC'))::bigint")
            .fetch_one(db.pool().primary())
            .await?;
    let start_ms = start_secs * 1000;
    let day = StatsWindow {
        start_at: Some(start_ms),
        end_at: Some(start_ms + 86_400_000),
    };
    sqlx::query("INSERT INTO usage_rollups_15m(scope,identity,bucket_start,entity_id,label,request_count,upstream_request_count,last_used_at,owner_user_id)
        SELECT s,'x',to_timestamp($1::bigint),'x',CASE WHEN s='model' THEN 'Alpha' ELSE 'X' END,3,4,to_timestamp($1::bigint + 5),CASE WHEN s='api_key' THEN 'u' END
        FROM unnest(ARRAY['global','project','api_key','project_api_key:x','worker','provider','model']) AS s").bind(start_secs).execute(db.pool().primary()).await?;
    sqlx::query("INSERT INTO model_rollups_15m(filter_scope,filter_id,model_kind,bucket_start,provider_id,model_key,label,request_count)
        SELECT 'provider','x',kind,to_timestamp($1::bigint),'x','m','M',3 FROM unnest(ARRAY['route','upstream']) AS kind").bind(start_secs).execute(db.pool().primary()).await?;
    sqlx::query("INSERT INTO usage_rollups_15m(scope,identity,bucket_start,entity_id,label,request_count,last_used_at)
        VALUES ('model','x',to_timestamp($1::bigint),'x','x',0,to_timestamp($1::bigint))")
        .bind(start_secs + 900)
        .execute(db.pool().primary()).await?;
    assert_eq!(
        stats.stats_by_model(day, StatsFilter::All).await?[0].model,
        "Alpha"
    );
    let filter = StatsFilter::Providers(vec!["x".into()]);
    assert_eq!(
        stats
            .stats_overview(day, filter.clone())
            .await?
            .total_requests,
        4
    );
    assert_eq!(
        stats
            .stats_overview(all, StatsFilter::All)
            .await?
            .total_requests,
        3
    );
    for f in [StatsFilter::All, filter] {
        assert_eq!(
            stats.stats_series(all, f.clone(), 900000).await?[0].bucket_start,
            start_ms
        );
        assert_eq!(
            stats.stats_by_model(day, f.clone()).await?[0].request_count,
            3
        );
        assert_eq!(
            stats.stats_upstream_models(day, f).await?[0].request_count,
            3
        );
    }
    assert_eq!(
        stats.stats_by_provider(day).await?[0].upstream_request_count,
        4
    );
    assert_eq!(
        stats.stats_by_worker(day).await?[0].upstream_request_count,
        4
    );
    assert_eq!(
        stats.stats_by_project(day).await?[0]
            .hourly_requests
            .context("hours")?[0],
        3
    );
    assert_eq!(
        stats.stats_by_project(all).await?[0].last_used_at,
        start_ms + 5000
    );
    for project in [None, Some("x")] {
        assert_eq!(
            stats.stats_by_api_key(day, project).await?[0]
                .owner_user_id
                .as_deref(),
            Some("u")
        );
        assert_eq!(
            stats.stats_by_source(day, project).await?[0].usage_source,
            "personal_key"
        );
    }
    assert!(!stats.route_scheduling_snapshot().await.stale);
    db.cleanup().await
}
