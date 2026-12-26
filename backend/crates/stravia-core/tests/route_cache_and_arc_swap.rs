use std::sync::Arc;

use stravia_core::db::models::{RouteConfig, RoutePurpose};
use stravia_core::router::RouteCache;

fn route(id: &str, model_id: &str) -> RouteConfig {
    RouteConfig {
        purpose: Some(RoutePurpose::Inference),
        web_search_bound: false,
        id: id.into(),
        model_id: model_id.into(),
        display_name: None,
        balance: "traffic_equalization".into(),
        is_enabled: true,
        created_at: String::new(),
        supported_thinking_levels: Vec::new(),
        max_output_tokens: None,
        context_window: None,
        supports_image_input: false,
        supports_remote_compaction: false,
        targets: Vec::new(),
        default_thinking_level: None,
        billing: None,
    }
}

#[test]
fn route_cache_o1_index_matches_linear_semantics_and_precedence() {
    let mut models = vec![
        route("route-a", "logical-a"),
        route("route-b", "route-a"),
        route("route-first", "dup-model"),
        route("route-second", "dup-model"),
        route("dup-id", "model-1"),
        route("dup-id", "model-2"),
        route("route-case", "Exact/Case"),
    ];
    for i in 0..256 {
        models.push(route(&format!("rt-{i}"), &format!("model-{i}")));
    }
    let cache = RouteCache::from_models(models);

    // model_id 命中优先于另一条路由的 route.id。
    assert_eq!(
        cache.resolve("logical-a").map(|r| r.id.as_str()),
        Some("route-a")
    );
    assert_eq!(
        cache.resolve("route-a").map(|r| r.id.as_str()),
        Some("route-b")
    );
    assert_eq!(
        cache.resolve("route-b").map(|r| r.id.as_str()),
        Some("route-b")
    );

    // 大小写严格区分。
    assert_eq!(
        cache.match_model("Exact/Case").map(|r| r.id.as_str()),
        Some("route-case")
    );
    assert!(cache.match_model("exact/case").is_none());
    assert!(cache.resolve("exact/case").is_none());

    // 重复键保留首次出现。
    assert_eq!(
        cache.match_model("dup-model").map(|r| r.id.as_str()),
        Some("route-first")
    );
    assert_eq!(
        cache.get_by_id("dup-id").map(|r| r.model_id.as_str()),
        Some("model-1")
    );

    // 未命中、空字符串与仅 route.id 命中均在严格 O(1) 索引上精确返回。
    assert!(cache.match_model("").is_none());
    assert!(cache.get_by_id("").is_none());
    assert!(cache.resolve("").is_none());
    assert!(cache.match_model("rt-42").is_none());
    assert_eq!(
        cache.get_by_id("rt-42").map(|r| r.model_id.as_str()),
        Some("model-42")
    );
    assert_eq!(cache.resolve("rt-42").map(|r| r.id.as_str()), Some("rt-42"));
    assert!(cache.resolve("totally-missing").is_none());

    let empty = RouteCache::from_models(Vec::new());
    assert!(empty.models().is_empty());
    assert!(empty.match_model("logical-a").is_none());
    assert!(empty.get_by_id("route-a").is_none());
    assert!(empty.resolve("logical-a").is_none());

    // 大表随机探针与线性扫描参考完全一致。
    for key in [
        "",
        "logical-a",
        "route-a",
        "route-b",
        "dup-model",
        "dup-id",
        "Exact/Case",
        "exact/case",
        "model-0",
        "model-127",
        "model-255",
        "rt-0",
        "rt-42",
        "rt-255",
        "missing",
    ] {
        let expected_match = cache
            .models()
            .iter()
            .find(|r| r.model_id == key)
            .map(|r| r.id.as_str());
        assert_eq!(
            cache.match_model(key).map(|r| r.id.as_str()),
            expected_match
        );
        let expected_resolve = cache
            .models()
            .iter()
            .find(|r| r.model_id == key)
            .or_else(|| cache.models().iter().find(|r| r.id == key))
            .map(|r| r.id.as_str());
        assert_eq!(cache.resolve(key).map(|r| r.id.as_str()), expected_resolve);
    }
}

#[tokio::test]
async fn arc_swap_route_cache_supports_concurrent_lock_free_reads_and_atomic_swap() {
    let initial = RouteCache::from_models(vec![route("r-0", "m-0")]);
    let slot = Arc::new(arc_swap::ArcSwap::from_pointee(initial));

    let readers: Vec<_> = (0..4)
        .map(|_| {
            let slot = Arc::clone(&slot);
            tokio::spawn(async move {
                for _ in 0..500 {
                    // 仅在同步局部块中读取 Guard，绝不跨 `.await`。
                    let hit = {
                        let snap = slot.load();
                        snap.models().len()
                    };
                    assert_eq!(hit, 1);
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();

    for step in 1..=50 {
        let next = RouteCache::from_models(vec![route(&format!("r-{step}"), &format!("m-{step}"))]);
        slot.store(Arc::new(next));
        tokio::task::yield_now().await;
    }

    for task in readers {
        task.await.expect("reader task");
    }
    let final_snap = slot.load();
    assert_eq!(
        final_snap.resolve("m-50").map(|r| r.id.as_str()),
        Some("r-50")
    );
}

#[tokio::test]
async fn gateway_arc_swap_hooks_and_model_cache_reload_work_end_to_end() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let config = stravia_core::config::GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    let storage: stravia_core::storage::DynStorage =
        Arc::new(stravia_core::storage::MemoryStorage::new(
            Vec::new(),
            vec![route("route-init", "model-init")],
            Vec::new(),
        ));
    let gw = stravia_core::Gateway::from_storage(config, storage).await?;

    // 1. model_cache 无锁读 + store_model_cache + reload_model_cache
    assert_eq!(
        gw.model_cache
            .load()
            .resolve("model-init")
            .map(|r| r.id.as_str()),
        Some("route-init")
    );
    {
        let _write = gw.lock_model_cache_write().await;
        gw.store_model_cache(RouteCache::from_models(vec![route(
            "route-swapped",
            "model-swapped",
        )]));
    }
    assert_eq!(
        gw.model_cache
            .load()
            .resolve("model-swapped")
            .map(|r| r.id.as_str()),
        Some("route-swapped")
    );
    assert!(gw.model_cache.load().resolve("model-init").is_none());

    gw.reload_model_cache().await?;
    assert_eq!(
        gw.model_cache
            .load()
            .resolve("model-init")
            .map(|r| r.id.as_str()),
        Some("route-init")
    );

    // 2. custom_currency ArcSwapOption 热切换与清空
    assert!(gw.custom_currency_snapshot().is_none());
    let rate = rust_decimal::Decimal::new(72, 1);
    let cny = stravia_core::pricing::CustomCurrency {
        symbol: "CNY".into(),
        usd_rate: rate,
        first_rate: rate,
        configured_at: "2026-12-25T00:00:00Z".into(),
    };
    gw.apply_custom_currency(Some(cny.clone()));
    assert_eq!(gw.custom_currency_snapshot().as_deref(), Some(&cny));
    gw.apply_custom_currency(None);
    assert!(gw.custom_currency_snapshot().is_none());

    // 3. Worker 控制面共享的 ArcSwap 槽替换后，旧读者仍持有原快照。
    let before = gw.worker_entitlement_provider();
    let replacement: Arc<dyn stravia_worker::WorkerEntitlementProvider> =
        Arc::new(stravia_worker::CeWorkerEntitlementProvider);
    gw.worker_entitlement_provider
        .store(Arc::new(Arc::clone(&replacement)));
    assert!(Arc::ptr_eq(&gw.worker_entitlement_provider(), &replacement));
    assert!(!Arc::ptr_eq(&before, &replacement));

    gw.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn local_artifact_store_settings_arc_swap_updates_and_rejects_invalid() -> anyhow::Result<()>
{
    use stravia_runtime_contract::artifact::{ArtifactSettings, ArtifactStore};

    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("artifacts.sqlite");
    let pool =
        sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=rwc", db_path.display())).await?;
    let store =
        stravia_core::agent::artifact::LocalArtifactStore::sqlite(pool, dir.path().join("blobs"));

    assert!(store.settings_snapshot().client_base_url.is_empty());

    let valid = ArtifactSettings {
        client_base_url: "https://example.invalid".to_owned(),
        ..Default::default()
    };
    store.configure(&valid).await?;
    assert_eq!(
        store.settings_snapshot().client_base_url,
        "https://example.invalid"
    );

    // 校验失败不得覆盖或清空此前已生效的配置。
    let invalid = ArtifactSettings {
        client_base_url: "not-a-valid-url".to_owned(),
        ..Default::default()
    };
    assert!(store.configure(&invalid).await.is_err());
    assert_eq!(
        store.settings_snapshot().client_base_url,
        "https://example.invalid"
    );

    // 再次写入新合法配置后读回立即反映新值。
    let updated = ArtifactSettings {
        client_base_url: "https://updated.invalid".to_owned(),
        ..Default::default()
    };
    store.configure(&updated).await?;
    assert_eq!(
        store.settings_snapshot().client_base_url,
        "https://updated.invalid"
    );

    Ok(())
}
