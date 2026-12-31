use super::Pg18DomainStore;
use crate::provider_models::*;
use crate::storage::traits::ProviderModelStore;
use rust_decimal::Decimal;
use std::time::{Duration, Instant};

use sqlx::PgPool;
use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel};

#[tokio::test]
#[ignore = "pg18"]
async fn retired_price_upgrade_preserves_snapshot_and_decimal_precision() {
    let admin = stravia_core_test_support::legacy_postgres_db(
        &crate::test_support::CoreMigrations,
        Some(5),
    )
    .await
    .unwrap();
    let pool = PgPool::from_native(admin.pool().primary().clone());
    let metadata = r#"{"id":"model","reasoning_efforts":["high","custom"],"modalities":{"input":["text","audio"],"output":["audio"]},"custom":"keep","cost":{"input":0.1234567890123456789012345678,"output":2,"cache_read":3,"cache_write":4,"reasoning":5,"input_audio":6,"output_audio":7,"context_over_200k":{"input":0.1234567890123456789012345678,"reasoning":5,"input_audio":6,"output_audio":7},"tiers":[{"tier":{"type":"context","size":100},"input":0.1234567890123456789012345678,"reasoning":5,"input_audio":6,"output_audio":7},{"tier":{"type":"context","size":200},"output":2,"reasoning":8}]}}"#;
    sqlx::query("INSERT INTO providers (id, name, protocol, base_url, api_key) VALUES ('provider', 'Provider', 'openai', 'https://example.com', 'key')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO provider_models (provider_id, model_id, source_kind, presence, revision, cost_input, metadata_json) VALUES ('provider','model','manual','present',7,0.1234567890123456789012345678,$1::jsonb)")
        .bind(metadata).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO provider_model_cost_rules (provider_id, model_id, rule_index, rule_kind, threshold_tokens, cost_input, cost_reasoning) VALUES ('provider','model',0,'tier',100,0.1234567890123456789012345678,5)")
        .execute(&pool).await.unwrap();
    let mut expected: serde_json::Value = serde_json::from_str(metadata).unwrap();
    let identity_before: (String, String, String, Option<String>) = sqlx::query_as(
        "SELECT provider_id, model_id, snapshot_state::text, metadata_source_provider_id FROM provider_models")
        .fetch_one(&pool).await.unwrap();
    let cost = expected["cost"].as_object_mut().unwrap();
    for key in ["reasoning", "input_audio", "output_audio"] {
        cost.remove(key);
    }
    for key in ["reasoning", "input_audio", "output_audio"] {
        cost.get_mut("context_over_200k")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(key);
    }
    for tier in cost.get_mut("tiers").unwrap().as_array_mut().unwrap() {
        for key in ["reasoning", "input_audio", "output_audio"] {
            tier.as_object_mut().unwrap().remove(key);
        }
    }
    sqlx::raw_sql(include_str!(
        "../../../migrations/postgres/0013_remove_extra_model_prices.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let (json, revision, price): (String, i64, String) = sqlx::query_as(
        "SELECT metadata_json::text, revision, cost_input::text FROM provider_models",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&json).unwrap(),
        expected
    );
    assert_eq!(revision, 7);
    assert_eq!(price, "0.1234567890123456789012345678");
    let rule_price: String =
        sqlx::query_scalar("SELECT cost_input::text FROM provider_model_cost_rules")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rule_price, price);
    let identity_after: (String, String, String, Option<String>) = sqlx::query_as(
        "SELECT provider_id, model_id, snapshot_state::text, metadata_source_provider_id FROM provider_models")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(identity_after, identity_before);
    let removed_columns: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.columns WHERE table_schema = current_schema() AND table_name IN ('provider_models','provider_model_cost_rules') AND column_name IN ('cost_reasoning','cost_input_audio','cost_output_audio')")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(removed_columns, 0);
    admin.cleanup().await.unwrap();
}

#[tokio::test]
#[ignore = "pg18"]
async fn model_specification_upgrade_preserves_data_and_target_maps() {
    let admin = stravia_core_test_support::legacy_postgres_db(
        &crate::test_support::CoreMigrations,
        Some(5),
    )
    .await
    .unwrap();
    let pool = PgPool::from_native(admin.pool().primary().clone());
    sqlx::raw_sql(r#"INSERT INTO providers (id, name, protocol, base_url, api_key) VALUES ('provider', 'Provider', 'openai', 'https://example.com', 'key');
        INSERT INTO models (id, model_id) VALUES ('route', 'client-model');
        INSERT INTO model_backends (id, model_id, provider_id, model) VALUES ('target', 'route', 'provider', 'model');
        INSERT INTO provider_models (provider_id, model_id, source_kind, presence, metadata_source_provider_id, revision, metadata_json)
        VALUES ('provider', 'model', 'discovered', 'present', 'catalog', 7,
        '{"id":"model","name":"Retained","attachment":true,"reasoning":true,"tool_call":true,"structured_output":true,"temperature":true,"interleaved":{"field":"reasoning_content"},"reasoning_levels":["low"],"thinking_toggle":true,"limit":{"context":12345,"input":100,"output":200},"reasoning_options":[{"type":"toggle"},{"type":"effort","values":[null,"default","null"," DEFAULT ","","none","high","custom","high"]},{"type":"budget_tokens","min":1024}],"custom":"keep"}');"#)
        .execute(&pool).await.unwrap();
    let retained_map = serde_json::json!([
        {"level":"low","control":{"type":"effort","value":"old-generated"},"source":"generated"},
        {"level":"high","control":{"type":"effort","value":"manual"},"source":"overridden"}
    ])
    .to_string();
    sqlx::query("UPDATE model_backends SET thinking_level_map = $1::jsonb WHERE id = 'target'")
        .bind(retained_map)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(r#"INSERT INTO provider_models (provider_id, model_id, source_kind, presence, metadata_json)
        VALUES ('provider', 'toggle-only', 'manual', 'present', '{"id":"toggle-only","reasoning":true,"reasoning_options":[{"type":"toggle"},{"type":"effort","values":[null,"default",""]}]}'),
               ('provider', 'already-explicit', 'manual', 'present', '{"id":"already-explicit","reasoning_efforts":[null,"default","null","xhigh","vendor-effort","xhigh"],"reasoning_options":[{"type":"effort","values":["xhigh","stale-effort"]}]}'),
               ('provider', 'explicit-empty', 'manual', 'present', '{"id":"explicit-empty","reasoning_efforts":[],"reasoning_options":[{"type":"effort","values":["stale-effort"]}]}');"#)
        .execute(&pool).await.unwrap();
    let original_map: String = sqlx::query_scalar(
        "SELECT thinking_level_map::text FROM model_backends WHERE id = 'target'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!(
        "../../../migrations/postgres/0006_model_specification.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let json: String = sqlx::query_scalar("SELECT metadata_json::text FROM provider_models WHERE provider_id = 'provider' AND model_id = 'model'").fetch_one(&pool).await.unwrap();
    let metadata: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        metadata["reasoning_efforts"],
        serde_json::json!(["none", "high", "custom"])
    );
    assert_eq!(metadata["limit"], serde_json::json!({"context":12345}));
    assert_eq!(metadata["custom"], "keep");
    assert_eq!(metadata["name"], "Retained");
    for key in [
        "attachment",
        "reasoning",
        "tool_call",
        "structured_output",
        "temperature",
        "interleaved",
        "reasoning_options",
        "reasoning_levels",
        "thinking_toggle",
    ] {
        assert!(metadata.get(key).is_none(), "obsolete key {key}");
    }
    let empty_json: String = sqlx::query_scalar(
        "SELECT metadata_json::text FROM provider_models WHERE model_id = 'toggle-only'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let empty: serde_json::Value = serde_json::from_str(&empty_json).unwrap();
    assert!(empty.get("reasoning_efforts").is_none());
    assert!(empty.get("reasoning_options").is_none());
    let explicit_json: String = sqlx::query_scalar(
        "SELECT metadata_json::text FROM provider_models WHERE model_id = 'already-explicit'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let explicit: serde_json::Value = serde_json::from_str(&explicit_json).unwrap();
    assert_eq!(
        explicit["reasoning_efforts"],
        serde_json::json!(["xhigh", "vendor-effort"])
    );
    let explicit_empty_json: String = sqlx::query_scalar(
        "SELECT metadata_json::text FROM provider_models WHERE model_id = 'explicit-empty'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let explicit_empty: serde_json::Value = serde_json::from_str(&explicit_empty_json).unwrap();
    assert!(explicit_empty.get("reasoning_efforts").is_none());
    let map: String = sqlx::query_scalar(
        "SELECT thinking_level_map::text FROM model_backends WHERE id = 'target'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(map, original_map);
    let state: (i64, Option<String>) = sqlx::query_as("SELECT revision, metadata_source_provider_id FROM provider_models WHERE model_id = 'model'").fetch_one(&pool).await.unwrap();
    assert_eq!(state, (7, Some("catalog".into())));
    admin.cleanup().await.unwrap();
}

use crate::provider_models::{ModelCost, SourceStamp};
use crate::thinking::{ThinkingLevelMapping, ThinkingMappingSource};

async fn seed_provider_and_model(storage: &Pg18DomainStore, pool: &PgPool) {
    sqlx::query(
        "INSERT INTO providers (id, name, protocol, base_url, api_key) VALUES ('provider', 'Provider', 'openai', 'https://example.com', 'key')",
    )
    .execute(pool)
    .await
    .expect("seed Provider");
    storage
        .create(
            NewProviderModelRecord {
                provider_id: "provider".into(),
                model_id: "model".into(),
                source_kind: ProviderModelSourceKind::Discovered,
                snapshot_state: SnapshotState::Unregistered,
                source_metadata: None,
                metadata_source_provider_id: Some("catalog".into()),
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                metadata: ProviderModelMetadata::bare("model"),
            },
            None,
        )
        .await
        .expect("seed Provider Model");
}

#[tokio::test]
#[ignore = "pg18"]
async fn route_projection_batches_legacy_specs_and_alias_candidates() {
    let admin = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[])
        .await
        .unwrap();
    let pool = PgPool::from_native(admin.pool().primary().clone());
    let storage = Pg18DomainStore::new(admin.pool().clone());
    seed_provider_and_model(&storage, &pool).await;
    sqlx::query("UPDATE provider_models SET metadata_json = $1::jsonb WHERE model_id = 'model'")
        .bind(serde_json::json!({"id":"model", "max_tokens":128000}).to_string())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE providers SET vendor = 'claude-code' WHERE id = 'provider'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO provider_models(provider_id, model_id, source_kind, presence, metadata_json) VALUES ('provider','unrelated','manual','present',$1::jsonb)")
        .bind(serde_json::json!({"id":1}).to_string()).execute(&pool).await.unwrap();
    for name in ["model", "MODEL"] {
        let key = ("provider".into(), name.into());
        let rows = storage
            .route_model_specs(&std::collections::HashSet::from([key.clone()]))
            .await
            .unwrap();
        assert_eq!(rows[&key].metadata.registered_output(), Some(128_000));
    }
    admin.cleanup().await.unwrap();
}

async fn insert_route(pool: &PgPool, storage_id: &str, route_id: &str, enabled: bool) {
    sqlx::query(
        "INSERT INTO models (id, model_id, is_enabled, purpose) VALUES ($1, $2, $3, 'inference')",
    )
    .bind(storage_id)
    .bind(route_id)
    .bind(enabled)
    .execute(pool)
    .await
    .expect("insert Route");
}

async fn insert_target(
    pool: &PgPool,
    target_id: &str,
    route_storage_id: &str,
    model: Option<&str>,
    priority: i32,
    map: &[ThinkingLevelMapping],
) {
    sqlx::query(
        "INSERT INTO model_backends (id, model_id, provider_id, model, enabled, priority, thinking_level_map) VALUES ($1, $2, 'provider', $3, true, $4, $5)",
    )
    .bind(target_id)
    .bind(route_storage_id)
    .bind(model)
    .bind(priority)
    .bind(sqlx::types::Json(map))
    .execute(pool)
    .await
    .expect("insert Target");
}

async fn target_map_in_db(pool: &PgPool, target_id: &str) -> Vec<ThinkingLevelMapping> {
    sqlx::query_scalar::<_, sqlx::types::Json<Vec<ThinkingLevelMapping>>>(
        "SELECT thinking_level_map FROM model_backends WHERE id = $1",
    )
    .bind(target_id)
    .fetch_one(pool)
    .await
    .expect("Target Thinking Level Map")
    .0
}

async fn config_epoch(pool: &PgPool) -> Option<i64> {
    sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE name = $1")
        .bind(crate::storage::CONFIG_EPOCH_KEY)
        .fetch_optional(pool)
        .await
        .expect("config_epoch")
        .map(|value| value.parse().expect("numeric config_epoch"))
}

/// Every level Generated+Hidden except the listed Overridden rows.
fn target_map(overrides: &[(ThinkingLevel, TargetThinkingControl)]) -> Vec<ThinkingLevelMapping> {
    ThinkingLevel::ALL
        .into_iter()
        .map(|level| {
            if let Some((_, control)) = overrides.iter().find(|(candidate, _)| *candidate == level)
            {
                ThinkingLevelMapping {
                    level,
                    control: control.clone(),
                    source: ThinkingMappingSource::Overridden,
                }
            } else {
                ThinkingLevelMapping {
                    level,
                    control: TargetThinkingControl::Hidden,
                    source: ThinkingMappingSource::Generated,
                }
            }
        })
        .collect()
}

/// A catalog-fresh Generated map: `low` becomes Effort("low"), the rest Hidden.
fn fresh_generated_map() -> Vec<ThinkingLevelMapping> {
    ThinkingLevel::ALL
        .into_iter()
        .map(|level| ThinkingLevelMapping {
            level,
            control: if level == ThinkingLevel::Low {
                TargetThinkingControl::Effort {
                    value: "low".into(),
                }
            } else {
                TargetThinkingControl::Hidden
            },
            source: ThinkingMappingSource::Generated,
        })
        .collect()
}

fn restore_input(expected_revision: i64) -> RestoreProviderModel {
    RestoreProviderModel {
        metadata: ProviderModelMetadata {
            name: Some("Fresh catalog name".into()),
            cost: Some(ModelCost {
                prices: PriceComponents::default(),
                context_over_200k: Some(PriceComponents {
                    input: Some(Decimal::new(3, 0)),
                    ..PriceComponents::default()
                }),
                tiers: Vec::new(),
                ..ModelCost::default()
            }),
            ..ProviderModelMetadata::bare("model")
        },
        snapshot_state: SnapshotState::Imported {
            source: SourceStamp::ProviderCatalog {
                provider_id: "catalog".into(),
            },
            pinned: std::collections::BTreeSet::new(),
        },
        expected_revision,
        generated_thinking_level_map: Some(fresh_generated_map()),
    }
}

fn map_row(map: &[ThinkingLevelMapping], level: ThinkingLevel) -> &ThinkingLevelMapping {
    map.iter().find(|row| row.level == level).expect("map row")
}

#[tokio::test]
#[ignore = "pg18"]
async fn restore_applies_snapshot_targets_and_epoch_atomically() {
    let admin = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[])
        .await
        .unwrap();
    let pool = PgPool::from_native(admin.pool().primary().clone());
    let storage = Pg18DomainStore::new(admin.pool().clone());
    seed_provider_and_model(&storage, &pool).await;
    insert_route(&pool, "route-1", "route-a", true).await;
    insert_route(&pool, "route-2", "route-b", false).await;
    insert_target(
        &pool,
        "target-1",
        "route-1",
        Some("model"),
        5,
        &target_map(&[(
            ThinkingLevel::High,
            TargetThinkingControl::Effort {
                value: "high".into(),
            },
        )]),
    )
    .await;
    insert_target(
        &pool,
        "target-2",
        "route-2",
        Some("model"),
        0,
        &target_map(&[]),
    )
    .await;
    insert_target(
        &pool,
        "target-3",
        "route-1",
        Some("other-model"),
        0,
        &target_map(&[]),
    )
    .await;
    insert_target(
        &pool,
        "target-4",
        "route-1",
        Some("unrelated-model"),
        0,
        &[],
    )
    .await;
    let epoch_before = config_epoch(&pool).await.unwrap();

    let result = storage
        .restore(
            "provider",
            "model",
            restore_input(1),
            &|_, _, _| Ok(()),
            &|| anyhow::Ok(()),
        )
        .await
        .expect("restore");
    let ProviderModelRestore::Applied {
        model,
        active_routes,
    } = result
    else {
        panic!("restore must apply");
    };

    assert_eq!(model.revision, 2);
    assert_eq!(model.metadata.name.as_deref(), Some("Fresh catalog name"));
    assert_eq!(
        model.metadata_source_provider_id.as_deref(),
        Some("catalog")
    );
    assert_eq!(
        model.snapshot_state,
        SnapshotState::Imported {
            source: SourceStamp::ProviderCatalog {
                provider_id: "catalog".into(),
            },
            pinned: std::collections::BTreeSet::new(),
        }
    );
    assert_eq!(model.cost_rules.len(), 1);
    assert_eq!(
        model.cost_rules[0].kind,
        ProviderModelCostRuleKind::ContextOver200k
    );
    assert_eq!(config_epoch(&pool).await, Some(epoch_before + 1));

    // The complete active Route snapshot was prepared inside the transaction.
    assert_eq!(active_routes.len(), 1);
    let route = &active_routes[0];
    assert_eq!(route.model_id.as_str(), "route-a");
    let target = route
        .targets
        .iter()
        .find(|target| target.id.as_str() == "target-1")
        .expect("matched Target");
    // The Target row was updated in place: identity and priority survive.
    assert_eq!(target.priority, 5);
    let high = map_row(&target.thinking_level_map, ThinkingLevel::High);
    assert_eq!(high.source, ThinkingMappingSource::Overridden);
    assert_eq!(
        high.control,
        TargetThinkingControl::Effort {
            value: "high".into()
        }
    );
    let low = map_row(&target.thinking_level_map, ThinkingLevel::Low);
    assert_eq!(low.source, ThinkingMappingSource::Generated);
    assert_eq!(
        low.control,
        TargetThinkingControl::Effort {
            value: "low".into()
        }
    );

    // 无关模型的 Target 保持不变；已禁用 Route 的匹配 Target 仍原地刷新。
    let other = target_map_in_db(&pool, "target-3").await;
    assert_eq!(
        map_row(&other, ThinkingLevel::Low).control,
        TargetThinkingControl::Hidden
    );
    assert!(target_map_in_db(&pool, "target-4").await.is_empty());
    let disabled = target_map_in_db(&pool, "target-2").await;
    assert_eq!(
        map_row(&disabled, ThinkingLevel::Low).control,
        TargetThinkingControl::Effort {
            value: "low".into()
        }
    );

    admin.cleanup().await.unwrap();
}

#[tokio::test]
#[ignore = "pg18"]
async fn restore_conflict_and_not_found_leave_state_untouched() {
    let admin = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[])
        .await
        .unwrap();
    let pool = PgPool::from_native(admin.pool().primary().clone());
    let storage = Pg18DomainStore::new(admin.pool().clone());
    seed_provider_and_model(&storage, &pool).await;
    insert_route(&pool, "route-1", "route-a", true).await;
    insert_target(
        &pool,
        "target-1",
        "route-1",
        Some("model"),
        0,
        &target_map(&[]),
    )
    .await;

    let epoch_before = config_epoch(&pool).await;
    let conflict = storage
        .restore(
            "provider",
            "model",
            restore_input(99),
            &|_, _, _| Ok(()),
            &|| anyhow::Ok(()),
        )
        .await
        .expect("stale revision check");
    assert!(matches!(conflict, ProviderModelRestore::Conflict));
    let missing = storage
        .restore(
            "provider",
            "ghost",
            restore_input(1),
            &|_, _, _| Ok(()),
            &|| anyhow::Ok(()),
        )
        .await
        .expect("missing model check");
    assert!(matches!(missing, ProviderModelRestore::NotFound));

    let model = storage
        .get("provider", "model")
        .await
        .unwrap()
        .expect("Provider Model");
    assert_eq!(model.revision, 1);
    assert_eq!(model.snapshot_state, SnapshotState::Unregistered);
    assert_eq!(model.metadata.name.as_deref(), Some("model"));
    assert_eq!(config_epoch(&pool).await, epoch_before);
    assert_eq!(
        map_row(
            &target_map_in_db(&pool, "target-1").await,
            ThinkingLevel::Low
        )
        .control,
        TargetThinkingControl::Hidden
    );

    admin.cleanup().await.unwrap();
}

#[tokio::test]
#[ignore = "pg18"]
async fn restore_permit_failure_rolls_back_everything() {
    let admin = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[])
        .await
        .unwrap();
    let pool = PgPool::from_native(admin.pool().primary().clone());
    let storage = Pg18DomainStore::new(admin.pool().clone());
    seed_provider_and_model(&storage, &pool).await;
    insert_route(&pool, "route-1", "route-a", true).await;
    insert_target(
        &pool,
        "target-1",
        "route-1",
        Some("model"),
        0,
        &target_map(&[]),
    )
    .await;

    let epoch_before = config_epoch(&pool).await;
    // A permit rejection must surface verbatim, not as a storage/sqlx error.
    let error = storage
        .restore(
            "provider",
            "model",
            restore_input(1),
            &|_, _, _| Ok(()),
            &|| anyhow::bail!("vendor write permit revoked"),
        )
        .await
        .expect_err("permit failure must abort restore");
    assert!(
        error.to_string().contains("vendor write permit revoked"),
        "{error}"
    );

    let model = storage
        .get("provider", "model")
        .await
        .unwrap()
        .expect("Provider Model");
    assert_eq!(model.revision, 1);
    assert_eq!(model.snapshot_state, SnapshotState::Unregistered);
    assert_eq!(model.metadata.name.as_deref(), Some("model"));
    assert!(model.cost_rules.is_empty());
    assert_eq!(config_epoch(&pool).await, epoch_before);
    assert_eq!(
        map_row(
            &target_map_in_db(&pool, "target-1").await,
            ThinkingLevel::Low
        )
        .control,
        TargetThinkingControl::Hidden
    );

    admin.cleanup().await.unwrap();
}

#[tokio::test]
#[ignore = "pg18"]
async fn restore_map_failure_rolls_back_everything() {
    let admin = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[])
        .await
        .unwrap();
    let pool = PgPool::from_native(admin.pool().primary().clone());
    let storage = Pg18DomainStore::new(admin.pool().clone());
    seed_provider_and_model(&storage, &pool).await;
    insert_route(&pool, "route-1", "route-a", true).await;
    let original_map = target_map(&[(
        ThinkingLevel::High,
        TargetThinkingControl::Effort {
            value: "max".into(),
        },
    )]);
    insert_target(
        &pool,
        "target-1",
        "route-1",
        Some("model"),
        0,
        &original_map,
    )
    .await;

    let epoch_before = config_epoch(&pool).await;
    // Generated 行未变，也必须检查模型不再声明的现有 Overridden 行；
    // 此时快照与成本规则已写入事务，校验失败必须全部回滚。
    let mut input = restore_input(1);
    input.metadata.reasoning_efforts = Some(vec!["low".into()]);
    input.generated_thinking_level_map = Some(target_map(&[]));
    let result = storage
        .restore(
            "provider",
            "model",
            input,
            &|_, metadata, map| {
                anyhow::ensure!(
                    map.iter().all(|row| crate::thinking::control_is_writable(
                        "openai-compatible",
                        metadata,
                        &row.control
                    )),
                    "unsupported manual control"
                );
                Ok(())
            },
            &|| Ok(()),
        )
        .await;
    assert!(result.is_err());

    let model = storage
        .get("provider", "model")
        .await
        .unwrap()
        .expect("Provider Model");
    assert_eq!(model.revision, 1);
    assert_eq!(model.snapshot_state, SnapshotState::Unregistered);
    assert!(model.cost_rules.is_empty());
    assert_eq!(config_epoch(&pool).await, epoch_before);
    assert_eq!(target_map_in_db(&pool, "target-1").await, original_map);

    admin.cleanup().await.unwrap();
}

#[tokio::test]
#[ignore = "pg18"]
async fn restore_waits_for_route_writer_and_uses_latest_override() {
    let admin = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[])
        .await
        .unwrap();
    let pool = PgPool::from_native(admin.pool().primary().clone());
    let storage = Pg18DomainStore::new(admin.pool().clone());
    seed_provider_and_model(&storage, &pool).await;
    insert_route(&pool, "route-1", "route-a", true).await;
    insert_target(&pool, "target-1", "route-1", Some("other-model"), 0, &[]).await;

    // 此前没有关联 Target；并发编辑将已有 Target 绑定到该模型，
    // 同时手工覆盖一行。重导入必须等待并读取新的绑定集合。
    let mut blocker = pool.begin().await.expect("blocker transaction");
    sqlx::query("UPDATE models SET display_name = 'blocking writer' WHERE id = 'route-1'")
        .execute(&mut *blocker)
        .await
        .expect("lock Route row");
    sqlx::query(
        "UPDATE model_backends SET model = 'model', thinking_level_map = $1 WHERE id = 'target-1'",
    )
    .bind(sqlx::types::Json(target_map(&[(
        ThinkingLevel::High,
        TargetThinkingControl::Effort {
            value: "high".into(),
        },
    )])))
    .execute(&mut *blocker)
    .await
    .expect("edit Target map");
    let blocker_xid: String = sqlx::query_scalar("SELECT txid_current()::text")
        .fetch_one(&mut *blocker)
        .await
        .expect("blocker transaction id");

    let restore_storage = storage.clone();
    let mut task = tokio::spawn(async move {
        restore_storage
            .restore(
                "provider",
                "model",
                restore_input(1),
                &|_, _, _| Ok(()),
                &|| anyhow::Ok(()),
            )
            .await
    });

    // 根据实际锁等待释放并发写入，不用固定延迟猜测调度顺序。
    let relation = "public.models";
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks WHERE NOT granted AND \
             ((locktype IN ('relation', 'tuple') AND relation = to_regclass($1)) OR \
              (locktype = 'transactionid' AND transactionid::text = $2))",
        )
        .bind(relation)
        .bind(&blocker_xid)
        .fetch_one(&pool)
        .await
        .expect("inspect pg_locks");
        if waiting > 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "restore never waited on the Route row lock"
        );
    }
    blocker.commit().await.expect("commit blocking write");

    let result = tokio::time::timeout(Duration::from_secs(10), &mut task)
        .await
        .expect("restore finishes once the Route writer commits")
        .expect("restore task")
        .expect("restore result");
    let ProviderModelRestore::Applied {
        model: _,
        active_routes,
    } = result
    else {
        panic!("restore must apply");
    };

    // The returned snapshot was read after the blocker committed.
    assert_eq!(
        active_routes[0].display_name.as_deref(),
        Some("blocking writer")
    );
    let map = &active_routes[0].targets[0].thinking_level_map;
    let high = map_row(map, ThinkingLevel::High);
    assert_eq!(high.source, ThinkingMappingSource::Overridden);
    assert_eq!(
        high.control,
        TargetThinkingControl::Effort {
            value: "high".into()
        }
    );
    assert_eq!(
        map_row(map, ThinkingLevel::Low).control,
        TargetThinkingControl::Effort {
            value: "low".into()
        }
    );

    admin.cleanup().await.unwrap();
}

#[tokio::test]
#[ignore = "pg18"]
async fn count_by_provider_aggregates_availability_and_route_purposes() {
    use crate::db::models::RoutePurpose;
    use crate::provider_models::ModelModalities;

    let admin = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[])
        .await
        .unwrap();
    let pool = PgPool::from_native(admin.pool().primary().clone());
    let storage = Pg18DomainStore::new(admin.pool().clone());
    for provider_id in ["text-only", "search-only", "disabled-only"] {
        sqlx::query(
            "INSERT INTO providers (id, name, protocol, base_url, api_key)
             VALUES ($1, $1, 'openai', 'https://example.com', 'key')",
        )
        .bind(provider_id)
        .execute(&pool)
        .await
        .expect("insert provider");
    }
    let record = |provider_id: &str,
                  model_id: &str,
                  selection_policy: ProviderModelSelectionPolicy,
                  output: Option<Vec<&str>>,
                  capabilities: Option<Vec<&str>>| {
        let mut metadata = ProviderModelMetadata::bare(model_id);
        metadata.schema_version = 1; // 本用例验证旧 capabilities 与输出模态的映射。
        metadata.modalities = output.map(|values| ModelModalities {
            input: vec!["text".into()],
            output: values.into_iter().map(str::to_owned).collect(),
        });
        if let Some(values) = capabilities {
            metadata
                .extensions
                .insert("capabilities".into(), serde_json::json!(values));
        }
        NewProviderModelRecord {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            source_kind: ProviderModelSourceKind::Discovered,
            snapshot_state: SnapshotState::Unregistered,
            source_metadata: None,
            metadata_source_provider_id: None,
            presence: ProviderModelPresence::Present,
            selection_policy,
            metadata,
        }
    };
    for item in [
        record(
            "text-only",
            "chat",
            ProviderModelSelectionPolicy::Auto,
            Some(vec!["text"]),
            Some(vec!["infer"]),
        ),
        record(
            "text-only",
            "disabled-img",
            ProviderModelSelectionPolicy::ForceDisabled,
            Some(vec!["image"]),
            None,
        ),
        record(
            "search-only",
            "searcher",
            ProviderModelSelectionPolicy::Auto,
            Some(vec!["text"]),
            Some(vec!["search"]),
        ),
        record(
            "disabled-only",
            "off",
            ProviderModelSelectionPolicy::ForceDisabled,
            Some(vec!["text", "image"]),
            None,
        ),
    ] {
        let mutation = storage.create(item, None).await.expect("create model");
        assert!(matches!(mutation, ProviderModelMutation::Applied(_)));
    }

    let counts = storage
        .count_by_provider()
        .await
        .expect("count_by_provider");
    assert_eq!(counts["text-only"].total, 2);
    assert_eq!(counts["text-only"].available, 1);
    assert_eq!(
        counts["text-only"].route_purposes(true),
        vec![RoutePurpose::Inference]
    );
    assert_eq!(counts["search-only"].route_purposes(false), vec![]);
    assert_eq!(
        counts["search-only"].route_purposes(true),
        vec![RoutePurpose::WebSearch]
    );
    assert_eq!(counts["disabled-only"].available, 0);
    assert_eq!(counts["disabled-only"].route_purposes(true), vec![]);

    admin.cleanup().await.unwrap();
}
