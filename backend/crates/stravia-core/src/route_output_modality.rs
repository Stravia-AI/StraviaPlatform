use crate::db::models::{PutRoute, RouteConfig, RoutePurpose};
use crate::storage::{SqliteStorage, Storage, pg18::Pg18DomainStore};
use serde_json::{Value, json};

const HISTORICAL_ROUTES: &str = r#"
INSERT INTO providers (id, name, protocol, base_url, api_key)
VALUES ('provider', 'Existing Provider', 'openai-compatible', 'http://127.0.0.1:1', 'synthetic');
INSERT INTO models (id, model_id, display_name, balance, is_enabled, default_thinking_level)
VALUES ('enabled-key', 'enabled-route', 'Enabled Route', 'latency_preference', TRUE, 'high'),
       ('disabled-key', 'disabled-route', 'Disabled Route', 'traffic_equalization', FALSE, NULL);
INSERT INTO model_backends (id, model_id, provider_id, model, enabled, priority, first_token_timeout_ms, target_retry_budget, target_cooldown_ms)
VALUES ('active-target', 'enabled-key', 'provider', 'dual-model', TRUE, 7, 12345, 2, 54321),
       ('backup-target', 'enabled-key', 'provider', 'image-model', FALSE, -3, 23456, 3, 65432),
       ('disabled-route-target', 'disabled-key', 'provider', 'image-model', TRUE, 9, 34567, 4, 76543);
INSERT INTO settings (name, value) VALUES ('media_generation_config', '{"enabled":false,"image":{"route_id":"disabled-route"}}');
"#;

fn rewrite(route: &RouteConfig, purpose: Option<RoutePurpose>) -> PutRoute {
    PutRoute {
        id: Some(route.id.clone()),
        model_id: route.model_id.clone(),
        display_name: route.display_name.clone(),
        purpose,
        selection_strategy: route.balance.clone(),
        is_enabled: route.is_enabled,
        targets: None,
        default_thinking_level: route.default_thinking_level.as_deref().map(|level| {
            serde_json::from_value(json!(level)).expect("valid historical Thinking Level")
        }),
        billing: None,
    }
}

async fn upgrade_and_preserve(storage: &dyn Storage) -> anyhow::Result<()> {
    let enabled = storage.routes().get("enabled-route").await?.unwrap();
    let disabled = storage.routes().get("disabled-route").await?.unwrap();
    assert_eq!(enabled.id.as_str(), "enabled-key");
    assert_eq!(disabled.id.as_str(), "disabled-key");
    assert!(enabled.is_enabled);
    assert!(!disabled.is_enabled);
    assert_eq!(enabled.display_name.as_deref(), Some("Enabled Route"));
    assert_eq!(enabled.balance, "latency_preference");
    assert_eq!(enabled.default_thinking_level.as_deref(), Some("high"));
    assert_eq!(disabled.balance, "traffic_equalization");
    assert_eq!(disabled.default_thinking_level, None);
    assert_eq!(enabled.purpose, Some(RoutePurpose::Inference));
    assert_eq!(disabled.purpose, Some(RoutePurpose::Inference));
    assert_eq!(enabled.targets.len(), 2);
    assert_eq!(disabled.targets.len(), 1);
    for (target, id, model, enabled, priority, timeout, retries, cooldown) in [
        (
            &enabled.targets[0],
            "active-target",
            "dual-model",
            true,
            7,
            12345,
            2,
            54321,
        ),
        (
            &enabled.targets[1],
            "backup-target",
            "image-model",
            false,
            -3,
            23456,
            3,
            65432,
        ),
        (
            &disabled.targets[0],
            "disabled-route-target",
            "image-model",
            true,
            9,
            34567,
            4,
            76543,
        ),
    ] {
        assert_eq!(target.id.as_str(), id);
        assert_eq!(target.provider_id().unwrap().as_str(), "provider");
        assert_eq!(target.model().unwrap().as_str(), model);
        assert_eq!(target.enabled, enabled);
        assert_eq!(target.priority, priority);
        assert_eq!(target.first_token_timeout_ms, timeout);
        assert_eq!(target.target_retry_budget, retries);
        assert_eq!(target.target_cooldown_ms, cooldown);
    }
    let original_enabled = serde_json::to_value(&enabled)?;
    let original_disabled = serde_json::to_value(&disabled)?;
    let mut toggle = rewrite(&enabled, enabled.purpose);
    toggle.is_enabled = false;
    let toggled = storage.routes().put(toggle).await?;
    assert_eq!(toggled.purpose, Some(RoutePurpose::Inference));
    let mut ordinary = rewrite(&toggled, toggled.purpose);
    ordinary.is_enabled = true;
    let unchanged = storage.routes().put(ordinary).await?;
    assert_eq!(serde_json::to_value(&unchanged)?, original_enabled);

    let repaired = storage
        .routes()
        .put(rewrite(&disabled, Some(RoutePurpose::ImageGeneration)))
        .await?;
    assert!(
        !repaired.is_enabled,
        "reconfiguration must not re-enable a disabled Route"
    );
    let mut expected = original_disabled;
    expected["purpose"] = json!("image_generation");
    assert_eq!(serde_json::to_value(&repaired)?, expected);
    assert_eq!(
        storage
            .routes()
            .get("enabled-route")
            .await?
            .unwrap()
            .purpose,
        Some(RoutePurpose::Inference)
    );

    let repaired = storage
        .routes()
        .put(rewrite(&enabled, Some(RoutePurpose::Inference)))
        .await?;
    let mut expected = original_enabled;
    expected["purpose"] = json!("inference");
    assert_eq!(serde_json::to_value(&repaired)?, expected);
    assert_reference(storage).await
}

async fn assert_reference(storage: &dyn Storage) -> anyhow::Result<()> {
    let reference: Value = serde_json::from_str(
        &storage
            .settings()
            .get("media_generation_config")
            .await?
            .unwrap(),
    )?;
    assert_eq!(
        reference,
        json!({"image": {"enabled": false}, "speech": {"enabled": false}})
    );
    Ok(())
}

async fn assert_reconstructed(storage: &dyn Storage) -> anyhow::Result<()> {
    let enabled = storage.routes().get("enabled-route").await?.unwrap();
    let disabled = storage.routes().get("disabled-route").await?.unwrap();
    assert_eq!(enabled.purpose, Some(RoutePurpose::Inference));
    assert_eq!(disabled.purpose, Some(RoutePurpose::ImageGeneration));
    assert!(enabled.is_enabled);
    assert!(!disabled.is_enabled);
    assert_eq!(enabled.targets[0].id.as_str(), "active-target");
    assert_eq!(disabled.targets[0].id.as_str(), "disabled-route-target");
    assert_reference(storage).await
}

async fn sqlite_upgrade(version: i64) -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let db_path = directory.path().join("routes.db");
    crate::test_support::seed_sqlite_file_through(&db_path, version).await?;
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await?;
    sqlx::raw_sql(HISTORICAL_ROUTES).execute(&pool).await?;
    if version >= 21 {
        sqlx::query("INSERT INTO models (id, model_id, output_modality) VALUES ('image-key', 'configured-image', 'image')")
            .execute(&pool)
            .await?;
    }
    crate::migrations::migrate_sqlite(&pool, None).await?;
    let storage = SqliteStorage::from_pool(pool.clone());
    upgrade_and_preserve(&storage).await?;
    if version >= 21 {
        assert_eq!(
            storage
                .routes()
                .get("configured-image")
                .await?
                .unwrap()
                .purpose,
            Some(RoutePurpose::ImageGeneration)
        );
    }
    for invalid in ["", "audio", "TEXT"] {
        assert!(
            sqlx::query("UPDATE models SET purpose = ? WHERE id = 'enabled-key'")
                .bind(invalid)
                .execute(&pool)
                .await
                .is_err()
        );
    }
    drop(storage);
    pool.close().await;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    crate::migrations::migrate_sqlite(&pool, None).await?;
    assert_reconstructed(&SqliteStorage::from_pool(pool.clone())).await?;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn sqlite_upgrade_defaults_unconfigured_routes_to_text_and_preserves_identity()
-> anyhow::Result<()> {
    tokio::try_join!(sqlite_upgrade(20), sqlite_upgrade(21))?;
    Ok(())
}

async fn postgres_upgrade(version: i64) -> anyhow::Result<()> {
    let isolated = stravia_core_test_support::legacy_postgres_db(
        &crate::test_support::CoreMigrations,
        Some(version),
    )
    .await?;
    let pool = sqlx::PgPool::from_native(isolated.pool().primary().clone());
    let result = async {
        sqlx::raw_sql(HISTORICAL_ROUTES).execute(&pool).await?;
        if version >= 21 {
            sqlx::query("INSERT INTO models (id, model_id, output_modality) VALUES ('image-key', 'configured-image', 'image')")
                .execute(&pool)
                .await?;
        }
        crate::migrations::migrate_postgres(&pool, None).await?;
        stravia_core_test_support::upgrade_legacy_postgres(&isolated, async |v2| {
            let config = v2.config().clone();
            let storage = Pg18DomainStore::new(v2.clone());
            upgrade_and_preserve(&storage).await?;
            if version >= 21 {
                assert_eq!(
                    storage.routes().get("configured-image").await?.unwrap().purpose,
                    Some(RoutePurpose::ImageGeneration)
                );
            }
            v2.close().await;
            for invalid in ["", "audio", "TEXT"] {
                assert!(
                    sqlx::query("UPDATE models SET purpose = $1 WHERE id = 'enabled-key'")
                        .bind(invalid)
                        .execute(&pool)
                        .await
                        .is_err()
                );
            }
            crate::migrations::migrate_postgres(&pool, None).await?;
            let reopened = stravia_db::DbPool::connect(config).await?;
            stravia_db::apply_ce_baseline(&reopened).await?;
            let reconstructed = Pg18DomainStore::new(reopened.clone());
            let assertions = assert_reconstructed(&reconstructed).await;
            reopened.close().await;
            assertions
        }).await
    }
    .await;
    isolated.cleanup().await?;
    result
}

#[tokio::test]
#[ignore = "pg18"]
async fn postgres_upgrade_defaults_unconfigured_routes_to_text_and_preserves_identity()
-> anyhow::Result<()> {
    let (v20, v21) = tokio::join!(postgres_upgrade(20), postgres_upgrade(21));
    v20?;
    v21?;
    Ok(())
}
