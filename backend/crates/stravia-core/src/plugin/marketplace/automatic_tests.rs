use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Json, Router,
    extract::State,
    http::Uri,
    response::{IntoResponse, Response},
    routing::get,
};
use parking_lot::RwLock;
use serde_json::{Value, json};

use super::{CATALOG, PUBLIC_KEY, PluginMarketplace, PreviewInstallRequest, SIGNATURE};
use crate::{
    Gateway,
    config::GatewayConfig,
    plugin::ConfirmPluginUpdate,
    storage::{DynStorage, MemoryStorage},
};

struct SignedSource {
    directory: PathBuf,
    selected: RwLock<String>,
    repository_id: u64,
    downloads: AtomicUsize,
    hold_releases: std::sync::atomic::AtomicBool,
    blocked: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl SignedSource {
    fn file(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.directory.join(&*self.selected.read()).join(name)).unwrap()
    }
}

async fn source(State(source): State<Arc<SignedSource>>, uri: Uri) -> Response {
    let path = uri.path();
    if path.ends_with("/releases") {
        if source.hold_releases.swap(false, Ordering::SeqCst) {
            source.blocked.notify_one();
            source.resume.notified().await;
        }
        let catalog: Value = serde_json::from_slice(&source.file(CATALOG)).unwrap();
        let artifact = &catalog["releases"][0]["artifact"];
        return Json(json!([{
            "id": 1, "tag_name": catalog["release_tag"], "draft": false, "prerelease": false,
            "html_url": "https://github.com/acme/auto/releases/tag/fixture",
            "assets": [
                {"id": 1, "name": CATALOG, "size": source.file(CATALOG).len()},
                {"id": 2, "name": SIGNATURE, "size": source.file(SIGNATURE).len()},
                {"id": 3, "name": PUBLIC_KEY, "size": source.file(PUBLIC_KEY).len()},
                {"id": 4, "name": artifact["filename"], "size": artifact["size"]},
            ]
        }]))
        .into_response();
    }
    if path.contains("/assets/") {
        let filename = path.rsplit('/').next().unwrap();
        if filename.ends_with(".zst") {
            source.downloads.fetch_add(1, Ordering::SeqCst);
        }
        return source.file(filename).into_response();
    }
    Json(json!({"id": source.repository_id, "full_name": "acme/auto", "private": false, "mirrored": true})).into_response()
}

struct Harness {
    gateway: Gateway,
    source: Arc<SignedSource>,
    source_id: String,
    _directory: tempfile::TempDir,
    server: tokio::task::JoinHandle<()>,
}

async fn test_gateway(
    storage: DynStorage,
    directory: &tempfile::TempDir,
    url: Option<String>,
) -> Gateway {
    let mut config = GatewayConfig {
        data_dir: directory.path().to_owned(),
        test_plugin_marketplace_url: url,
        ..Default::default()
    };
    if storage
        .bootstrap()
        .persistence_backend()
        .unwrap()
        .is_some_and(|backend| backend.is_pg18())
    {
        config.cache.redis_url =
            Some(std::env::var("STRAVIA_TEST_REDIS_URL").expect("isolated Redis URL"));
    }
    Gateway::from_storage(config, storage).await.unwrap()
}

impl Harness {
    async fn new(initial: &str) -> Self {
        Self::with_storage(
            initial,
            Arc::new(MemoryStorage::new(vec![], vec![], vec![])),
        )
        .await
    }

    async fn with_storage(initial: &str, storage: DynStorage) -> Self {
        let source_state = Arc::new(SignedSource {
            directory: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../target/vendor-test-fixtures/marketplace"),
            selected: RwLock::new(initial.into()),
            repository_id: 424242,
            downloads: AtomicUsize::new(0),
            hold_releases: Default::default(),
            blocked: Default::default(),
            resume: Default::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .fallback(get(source))
            .with_state(Arc::clone(&source_state));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let gateway = test_gateway(storage, &directory, Some(url)).await;
        let market = &gateway.marketplace;
        let source_id = {
            market
                .patch_source(&gateway, super::OFFICIAL_SOURCE_ID, Some(false), None, None)
                .await
                .unwrap();
            let preview = market
                .source_preview("admin", "https://github.com/acme/auto", None)
                .await
                .unwrap();
            market
                .source_confirm("admin", &preview.preview_id)
                .await
                .unwrap()
                .id
        };
        market.refresh(&gateway, Some(&source_id)).await.unwrap();
        let h = Self {
            gateway,
            source: source_state,
            source_id,
            _directory: directory,
            server,
        };
        h.install().await;
        h
    }

    async fn install(&self) {
        let gateway = &self.gateway;
        let market = &gateway.marketplace;
        let source_id = &self.source_id;
        let view = market.view(gateway).await.unwrap();
        let release = &view
            .entries
            .iter()
            .find(|entry| &entry.source_id == source_id)
            .unwrap()
            .releases[0];
        let preview = market
            .preview_install(
                gateway,
                "admin",
                PreviewInstallRequest {
                    source_id: source_id.clone(),
                    release_id: release.release_id,
                    vendor_id: release.catalog.vendor_id.clone(),
                    version: release.catalog.version.clone(),
                    catalog_sha256: release.catalog_sha256.clone(),
                },
                None,
            )
            .await
            .unwrap();
        gateway
            .admin()
            .confirm_vendor_plugin(ConfirmPluginUpdate {
                preview_id: preview.id,
                allow_data_discard: false,
            })
            .await
            .unwrap();
    }

    async fn version(&self) -> String {
        self.gateway
            .admin()
            .list_vendor_plugins()
            .await
            .unwrap()
            .into_iter()
            .find(|plugin| plugin.vendor_id == "fixture.lifecycle")
            .unwrap()
            .version
    }

    async fn update(&self, target: &str, auto_update: bool) -> super::MarketplaceView {
        self.set_auto_update(auto_update).await;
        *self.source.selected.write() = target.into();
        self.gateway
            .marketplace
            .refresh(&self.gateway, Some(&self.source_id))
            .await
            .unwrap()
    }

    async fn set_auto_update(&self, auto_update: bool) {
        self.gateway
            .marketplace
            .patch_source(
                &self.gateway,
                &self.source_id,
                None,
                None,
                Some(auto_update),
            )
            .await
            .unwrap();
    }

    async fn settled(&self) -> super::MarketplaceView {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let view = self.gateway.marketplace.view(&self.gateway).await.unwrap();
                if view.pending_auto_updates.is_empty() {
                    return view;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("automatic evaluation did not finish")
    }

    async fn downloads(&self) -> usize {
        self.source.downloads.load(Ordering::SeqCst)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[tokio::test]
async fn manual_install_without_a_scheduled_evaluation_is_not_pending() {
    let h = Harness::new("v1").await;
    let market = &h.gateway.marketplace;
    // 还原已启用的来源，不触发 PATCH 的后台任务。手动安装没有对应评估记录。
    let source = market
        .store
        .get_source(&h.source_id)
        .await
        .unwrap()
        .unwrap();
    market
        .store
        .patch_source_settings(&source, None, None, Some(true), None)
        .await
        .unwrap();
    let view = market.view(&h.gateway).await.unwrap();
    assert!(
        view.sources
            .iter()
            .any(|s| s.id == h.source_id && s.auto_update)
    );
    assert!(view.auto_updates.is_empty());
    assert!(view.pending_auto_updates.is_empty());
}

#[tokio::test]
async fn source_switch_waits_for_current_revision_even_when_status_is_unchanged() {
    let h = Harness::new("v1").await;
    let market = &h.gateway.marketplace;
    let gate = market.automatic_coordinator.lock().await;
    h.set_auto_update(true).await;
    let queued = market.view(&h.gateway).await.unwrap();
    assert_eq!(queued.pending_auto_updates, ["fixture.lifecycle"]);
    assert!(queued.auto_updates.is_empty());
    drop(gate);
    h.settled().await;
    let gate = market.automatic_coordinator.lock().await;
    let evaluated = market.view(&h.gateway).await.unwrap();
    assert!(evaluated.pending_auto_updates.is_empty());
    assert_eq!(evaluated.auto_updates[0].state, "up_to_date");
    market
        .patch_source(
            &h.gateway,
            super::OFFICIAL_SOURCE_ID,
            None,
            None,
            Some(true),
        )
        .await
        .unwrap();
    let previous = market.view(&h.gateway).await.unwrap();
    assert_eq!(previous.auto_updates[0].state, "up_to_date");
    assert_eq!(previous.pending_auto_updates, ["fixture.lifecycle"]);
    drop(gate);
    let current = h.settled().await;
    assert_eq!(current.auto_updates[0].state, "up_to_date");
    assert!(current.pending_auto_updates.is_empty());
}

#[tokio::test]
async fn unrelated_refresh_cannot_settle_a_slow_channel_change() {
    let mut h = Harness::new("v1").await;
    h.set_auto_update(true).await;
    h.settled().await;
    let market = &h.gateway.marketplace;
    market
        .patch_source(
            &h.gateway,
            super::OFFICIAL_SOURCE_ID,
            Some(true),
            None,
            Some(true),
        )
        .await
        .unwrap();
    h.settled().await;
    h.gateway.config.marketplace_background_refresh = true;
    *h.source.selected.write() = "v2".into();
    h.source.hold_releases.store(true, Ordering::SeqCst);
    market
        .patch_source(&h.gateway, &h.source_id, None, Some(true), None)
        .await
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        h.source.blocked.notified(),
    )
    .await
    .unwrap();
    let during = market
        .refresh(&h.gateway, Some(super::OFFICIAL_SOURCE_ID))
        .await
        .unwrap();
    h.source.resume.notify_one();
    assert_eq!(during.pending_auto_updates, ["fixture.lifecycle"]);
    assert_eq!(during.auto_updates[0].installed_version, "1.0.0");
    let finished = h.settled().await;
    assert_eq!(finished.auto_updates[0].installed_version, "2.0.0");
    assert_eq!(h.version().await, "2.0.0");
}

#[tokio::test]
async fn checked_source_switch_keeps_slow_refresh_until_new_catalog_is_evaluated()
-> anyhow::Result<()> {
    let mut h = Harness::new("v1").await;
    h.set_auto_update(true).await;
    h.settled().await;
    let market = &h.gateway.marketplace;
    let b = market
        .patch_source(
            &h.gateway,
            super::OFFICIAL_SOURCE_ID,
            Some(true),
            None,
            None,
        )
        .await?;
    let check = market.store.begin_source_check(&b).await?;
    market
        .store
        .record_source_check(&b.id, b.trust_revision, check, super::now(), None, None)
        .await?;
    h.gateway.config.marketplace_background_refresh = true;
    *h.source.selected.write() = "v2".into();
    h.source.hold_releases.store(true, Ordering::SeqCst);
    market
        .patch_source(&h.gateway, &h.source_id, None, Some(true), None)
        .await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        h.source.blocked.notified(),
    )
    .await?;
    let switched = market
        .patch_source(&h.gateway, &b.id, None, None, Some(true))
        .await?;
    assert!(switched.succeeded_at.is_some());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while market.automatic_work.lock().0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let during = market.view(&h.gateway).await?;
    h.source.resume.notify_one();
    assert_eq!(during.pending_auto_updates, ["fixture.lifecycle"]);
    assert_eq!(during.auto_updates[0].installed_version, "1.0.0");
    let after = h.settled().await;
    assert_eq!(after.auto_updates[0].installed_version, "2.0.0");
    assert_eq!(h.version().await, "2.0.0");
    Ok(())
}

#[test]
fn leases_require_a_valid_phase_time_and_uuid() {
    let now = 10_000;
    let id = uuid::Uuid::new_v4();
    for lease in [
        format!("refresh:{now}:{id}"),
        format!("evaluate:10300:{id}"),
    ] {
        assert!(super::automatic::lease_active(&lease, now));
    }
    for lease in [
        format!("refresh:{now}"),
        format!("refresh:{now}:{id}:extra"),
        format!("other:{now}:{id}"),
        format!("refresh:{now}:invalid"),
        format!("evaluate:10301:{id}"),
        format!("refresh:9223372036854775807:{id}"),
        format!("refresh:+10000:{id}"),
        format!("refresh:9100:{id}"),
    ] {
        assert!(!super::automatic::lease_active(&lease, now), "{lease}");
    }
}

#[tokio::test]
async fn periodic_competitors_cannot_advance_the_winners_generation() -> anyhow::Result<()> {
    for expired in [false, true] {
        let h = Harness::new("v1").await;
        let gw = &h.gateway;
        let market = &gw.marketplace;
        h.set_auto_update(true).await;
        let view = h.settled().await;
        let source = view.sources.iter().find(|s| s.id == h.source_id).unwrap();
        market
            .patch_source(gw, &source.id, None, Some(true), None)
            .await?;
        if expired {
            gw.storage
                .settings()
                .set(
                    &crate::plugin::store::batch_key("fixture.lifecycle"),
                    &format!("refresh:1:{}", uuid::Uuid::new_v4()),
                )
                .await?;
        }
        let base = gw.config.test_plugin_marketplace_url.as_ref().unwrap();
        let peer = PluginMarketplace::new(
            Arc::new(gw.storage.vendor_plugins().clone()),
            super::client::MarketClient::with_test_origins(
                gw.storage.clone(),
                base.clone(),
                base.clone(),
                base.clone(),
            )?,
        );
        let now = super::now();
        // 两节点先完成同一轮扫描，再让甲进入目录请求，乙用相同快照尝试认领。
        let (a, b) = tokio::try_join!(
            market.recover_evaluations(gw, now),
            peer.recover_evaluations(gw, now)
        )?;
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        *h.source.selected.write() = "v2".into();
        h.source.hold_releases.store(true, Ordering::SeqCst);
        let winner = market.refresh_sources(gw, a, None, Some(now));
        let competitor = async {
            h.source.blocked.notified().await;
            peer.refresh_sources(gw, b, None, Some(now)).await?;
            let during = peer.view(gw).await?;
            h.source.resume.notify_one();
            assert_eq!(during.pending_auto_updates, ["fixture.lifecycle"]);
            assert_eq!(during.auto_updates[0].installed_version, "1.0.0");
            Ok::<_, super::MarketError>(())
        };
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::try_join!(winner, competitor)
        })
        .await??;
        assert_eq!(h.version().await, "2.0.0");
        assert!(market.view(gw).await?.pending_auto_updates.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn superseded_generation_cannot_settle_from_the_previous_catalog() -> anyhow::Result<()> {
    let h = Harness::new("v1").await;
    h.set_auto_update(true).await;
    let view = h.settled().await;
    let source = view.sources.iter().find(|s| s.id == h.source_id).unwrap();
    let gw = &h.gateway;
    let market = &gw.marketplace;
    h.source.hold_releases.store(true, Ordering::SeqCst);
    let stale = market.refresh(gw, Some(&h.source_id));
    let advance = async {
        h.source.blocked.notified().await;
        let token = market.store.begin_source_check(source).await;
        h.source.resume.notify_one();
        token.unwrap()
    };
    let (result, _) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(stale, advance)
    })
    .await?;
    let stale = result?;
    assert!(stale.pending_auto_updates.is_empty());
    assert_eq!(stale.auto_updates[0].state, "failed");
    assert_eq!(h.version().await, "1.0.0");
    Ok(())
}

#[tokio::test]
async fn compound_patch_replaces_the_targets_blocked_refresh() -> anyhow::Result<()> {
    let mut h = Harness::new("v1").await;
    h.set_auto_update(true).await;
    h.settled().await;
    h.gateway.config.marketplace_background_refresh = true;
    let gw = &h.gateway;
    let market = &gw.marketplace;
    h.source.hold_releases.store(true, Ordering::SeqCst);
    let old = market.refresh(gw, Some(&h.source_id));
    let switch = async {
        h.source.blocked.notified().await;
        // B 已进入刷新，挂起在来源锁上。只需第二个安装的持久元数据，
        // 在恢复 A 的请求前移除它，不把 fixture.lifecycle 当成另一供应商加载。
        let mut b = market.store.get_source(&h.source_id).await?.unwrap();
        b.id = "424243".into();
        b.repository_id = 424243;
        b.repository = "acme/second".into();
        b.url = "https://github.com/acme/second".into();
        market.store.put_source(&b, None).await?;
        let mut second = market.store.get("fixture.lifecycle").await?.unwrap();
        second.vendor_id = "fixture.second".into();
        let mut origin = crate::plugin::store::parse_install_origin(&second)?.unwrap();
        origin.source_id = b.id.clone();
        origin.repository_id = b.repository_id;
        origin.repository = b.repository.clone();
        second.origin = Some(serde_json::to_string(&origin)?);
        market
            .store
            .record_seen_digest(&b.id, &second.vendor_id, &second.version, &second.digest)
            .await?;
        market.store.install(&second, None, &[]).await?;
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        market
            .refresh_locks
            .lock()
            .insert(b.id.clone(), lock.clone());
        let gate = lock.lock().await;
        let second_batch = market
            .reserve_evaluation(std::slice::from_ref(&b))
            .await?
            .unwrap();
        let slow_b = market.refresh_source_with_batch(b.clone(), Some(&second_batch), None);
        tokio::pin!(slow_b);
        assert!(futures::poll!(&mut slow_b).is_pending());
        assert!(market.is_source_refreshing(&b.id));
        market
            .patch_source(gw, &h.source_id, None, Some(true), Some(true))
            .await?;
        let second_key = crate::plugin::store::batch_key(&second.vendor_id);
        assert_eq!(
            gw.storage.settings().get(&second_key).await?,
            Some(second_batch.clone())
        );
        market
            .store
            .uninstall(&second.vendor_id, second.revision)
            .await?;
        drop(gate);
        h.source.hold_releases.store(true, Ordering::SeqCst);
        h.source.resume.notify_one();
        h.source.blocked.notified().await;
        let during = market.view(gw).await?;
        *h.source.selected.write() = "v2".into();
        h.source.resume.notify_one();
        assert_eq!(during.pending_auto_updates, ["fixture.lifecycle"]);
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::try_join!(async { old.await.map_err(anyhow::Error::from) }, switch)
    })
    .await??;
    let finished = h.settled().await;
    assert_eq!(finished.auto_updates[0].installed_version, "2.0.0");
    assert_eq!(h.version().await, "2.0.0");
    Ok(())
}

#[tokio::test]
async fn periodic_scan_reclaims_only_expired_or_ineligible_installations() -> anyhow::Result<()> {
    let h = Harness::new("v1").await;
    let gw = &h.gateway;
    let market = &gw.marketplace;
    let peer = PluginMarketplace::new(
        Arc::new(gw.storage.vendor_plugins().clone()),
        super::client::MarketClient::new(gw.storage.clone(), None, gw.config.system_proxy_source),
    );
    h.set_auto_update(true).await;
    let view = h.settled().await;
    let source = view.sources.iter().find(|s| s.id == h.source_id).unwrap();
    assert!(!super::source_is_due(source, super::now()));
    let key = crate::plugin::store::batch_key("fixture.lifecycle");
    let active = market.reserve_evaluation(&view.sources).await?.unwrap();
    // 等待快照期间其他实例已起租，不能按旧扫描时间回收新租约。
    peer.recover_evaluations(gw, super::now() - 600).await?;
    peer.refresh_due(gw).await?;
    assert_eq!(gw.storage.settings().get(&key).await?, Some(active.clone()));
    assert_eq!(
        peer.view(gw).await?.pending_auto_updates,
        ["fixture.lifecycle"]
    );
    let expired = format!(
        "evaluate:{}:{}",
        super::now() - super::automatic::BATCH_LEASE_SECS,
        uuid::Uuid::new_v4()
    );
    let now = super::now();
    let id = uuid::Uuid::new_v4();
    for old in [
        expired,
        format!("refresh:{now}"),
        format!("refresh:{now}:{id}:extra"),
        format!("invalid:{now}:{id}"),
        format!("evaluate:{now}:bad"),
        format!("refresh:{}:{id}", now + 3600),
    ] {
        gw.storage.settings().set(&key, &old).await?;
        peer.refresh_due(gw).await?;
        let recovered = peer.view(gw).await?;
        assert!(recovered.pending_auto_updates.is_empty(), "{old}");
        assert_eq!(recovered.auto_updates[0].state, "up_to_date");
    }
    // 旧版无租期的 UUID 也应在首个 tick 接管。目录过期时，刷新前不能放开安装。
    gw.storage
        .settings()
        .set(&key, &uuid::Uuid::new_v4().to_string())
        .await?;
    let due = super::now() + super::SUCCESS_CACHE_TTL_SECS;
    let targets = market.recover_evaluations(gw, due).await?;
    assert!(targets.iter().any(|s| s.id == source.id));
    assert_eq!(
        market.view(gw).await?.pending_auto_updates,
        ["fixture.lifecycle"]
    );
    market.refresh_sources(gw, targets, None, Some(due)).await?;
    assert!(market.view(gw).await?.pending_auto_updates.is_empty());
    for blocked in [false, true] {
        let current = market
            .patch_source(gw, &source.id, Some(blocked), None, None)
            .await?;
        market.reserve_evaluation(&view.sources).await?;
        if blocked {
            market
                .store
                .mark_source_key_changed(
                    &current.id,
                    current.trust_revision,
                    &current.fingerprint,
                    "rotated",
                )
                .await?;
        }
        peer.refresh_due(gw).await?;
        let failed = peer.view(gw).await?;
        assert!(failed.pending_auto_updates.is_empty());
        assert_eq!(failed.auto_updates[0].state, "failed");
        assert_eq!(h.version().await, "1.0.0");
    }
    Ok(())
}

#[tokio::test]
async fn channel_refresh_preserves_the_lock_over_a_same_revision_failure() {
    let mut h = Harness::new("v1").await;
    let market = &h.gateway.marketplace;
    market
        .patch_source(&h.gateway, &h.source_id, Some(false), None, Some(true))
        .await
        .unwrap();
    let previous = h.settled().await;
    assert_eq!(previous.auto_updates[0].state, "failed");
    market
        .patch_source(&h.gateway, &h.source_id, Some(true), None, None)
        .await
        .unwrap();
    h.gateway.config.marketplace_background_refresh = true;
    let gate = market.automatic_coordinator.lock().await;
    let revision = h
        .gateway
        .storage
        .settings()
        .get("vendor_plugin_auto_update_revision")
        .await
        .unwrap()
        .unwrap();
    let old_batch = market
        .reserve_evaluation(&previous.sources)
        .await
        .unwrap()
        .unwrap();
    market
        .patch_source(&h.gateway, &h.source_id, None, Some(true), None)
        .await
        .unwrap();
    let queued = market.view(&h.gateway).await.unwrap();
    assert_eq!(queued.pending_auto_updates, ["fixture.lifecycle"]);
    assert_eq!(queued.auto_updates[0].state, "failed");
    assert_eq!(
        h.gateway
            .storage
            .settings()
            .get("vendor_plugin_auto_update_revision")
            .await
            .unwrap()
            .unwrap(),
        revision
    );
    assert!(
        !market
            .save_automatic_status(&h.gateway, &previous.auto_updates[0], &revision, &old_batch)
            .await
            .unwrap()
    );
    drop(gate);
    let current = h.settled().await;
    assert_eq!(current.auto_updates[0].state, "up_to_date");
    assert!(
        !market
            .save_automatic_status(&h.gateway, &previous.auto_updates[0], &revision, &old_batch)
            .await
            .unwrap()
    );
    assert_eq!(
        market.view(&h.gateway).await.unwrap().auto_updates[0].state,
        "up_to_date"
    );
}

async fn shared_queue_and_reinstall(storage: DynStorage, reader: DynStorage) {
    const VENDOR: &str = "fixture.lifecycle";
    let other_dir = tempfile::tempdir().unwrap();
    let other = if reader.vendor_plugins().is_persistent() {
        Some(test_gateway(reader, &other_dir, None).await)
    } else {
        None
    };
    let h = Box::pin(Harness::with_storage("v1", storage)).await;
    let gw = &h.gateway;
    // 内存存储只启动一次运行时，第二个市场实例有独立的本地队列和协调器。
    let other = other.unwrap_or_else(|| {
        let mut reader = gw.clone();
        reader.marketplace = Arc::new(PluginMarketplace::new(
            Arc::new(gw.storage.vendor_plugins().clone()),
            super::client::MarketClient::new(
                gw.storage.clone(),
                None,
                gw.config.system_proxy_source,
            ),
        ));
        reader
    });
    let market = &gw.marketplace;
    let gate = market.automatic_coordinator.lock().await;
    let batch_key = crate::plugin::store::batch_key(VENDOR);
    market
        .patch_source(gw, super::OFFICIAL_SOURCE_ID, None, None, Some(true))
        .await
        .unwrap();
    assert!(
        gw.storage
            .settings()
            .get(&batch_key)
            .await
            .unwrap()
            .is_none()
    );
    h.set_auto_update(true).await;
    let queued = other.marketplace.view(&other).await.unwrap();
    assert_eq!(queued.pending_auto_updates, [VENDOR]);
    assert!(queued.auto_updates.is_empty());
    drop(gate);
    let evaluated = h.settled().await;
    let mut late = evaluated.auto_updates[0].clone();
    assert_eq!(late.state, "up_to_date");
    assert!(
        other
            .marketplace
            .view(&other)
            .await
            .unwrap()
            .pending_auto_updates
            .is_empty()
    );
    let revision = gw
        .storage
        .settings()
        .get("vendor_plugin_auto_update_revision")
        .await
        .unwrap()
        .unwrap();
    // 两个节点持有同一份到期快照；竞争者不能推进检查代次，否则甲的结果无法提交。
    let source = evaluated
        .sources
        .iter()
        .find(|s| s.id == h.source_id)
        .unwrap();
    const T: i64 = 4_000_000_000;
    for expired in [false, true] {
        if expired {
            gw.storage
                .settings()
                .set(&batch_key, &format!("refresh:1:{}", uuid::Uuid::new_v4()))
                .await
                .unwrap();
        }
        // 甲在 T 扫描，直到乙在 T+301 起租后才拿到门锁。旧 T 会把乙误判成远未来。
        let mut second = super::PeriodicClaim {
            scanned_at: T,
            clock: || T + 302,
            batch: None,
        };
        let mut first = super::PeriodicClaim {
            scanned_at: T,
            clock: || T + 301,
            batch: None,
        };
        let winner = market
            .store
            .begin_refresh_check(source, None, Some(&mut first))
            .await
            .unwrap();
        let loser = other
            .marketplace
            .store
            .begin_refresh_check(source, None, Some(&mut second))
            .await
            .unwrap_err();
        assert_eq!(super::refresh_storage_error(loser).code, "source_changed");
        assert!(second.batch.is_none());
        let first = first.batch.unwrap();
        assert!(first.starts_with(&format!("refresh:{}:", T + 301)));
        assert_eq!(
            gw.storage.settings().get(&batch_key).await.unwrap(),
            Some(first.clone())
        );
        market
            .store
            .record_source_check(
                &source.id,
                source.trust_revision,
                winner,
                super::now(),
                None,
                None,
            )
            .await
            .unwrap();
        market.evaluate_batch(gw, Some(first)).await.unwrap();
    }
    // 三后端同样禁止无关开关抢占目录刷新，且周期扫描不覆盖另一节点的新租约。
    let held = market
        .reserve_evaluation(&evaluated.sources)
        .await
        .unwrap()
        .unwrap();
    market
        .patch_source(gw, super::OFFICIAL_SOURCE_ID, None, None, Some(false))
        .await
        .unwrap();
    other.marketplace.refresh_due(&other).await.unwrap();
    assert_eq!(
        gw.storage
            .settings()
            .get(&batch_key)
            .await
            .unwrap()
            .as_deref(),
        Some(held.as_str())
    );
    market.evaluate_batch(gw, Some(held)).await.unwrap();
    assert!(
        market
            .view(gw)
            .await
            .unwrap()
            .pending_auto_updates
            .is_empty()
    );
    let previous = market
        .reserve_evaluation(&evaluated.sources)
        .await
        .unwrap()
        .unwrap();
    let successor = market
        .reserve_evaluation(&evaluated.sources)
        .await
        .unwrap()
        .unwrap();
    let status_key = crate::plugin::store::status_key(VENDOR);
    // 状态损坏使市场读取失败；旧任务收尾不能解除后继批次。
    gw.storage.settings().set(&status_key, "{").await.unwrap();
    assert!(market.evaluate_batch(gw, Some(previous)).await.is_err());
    assert_eq!(
        gw.storage
            .settings()
            .get(&batch_key)
            .await
            .unwrap()
            .as_deref(),
        Some(successor.as_str())
    );
    assert!(market.evaluate_batch(gw, Some(successor)).await.is_err());
    let failed = other.marketplace.view(&other).await.unwrap();
    assert!(failed.pending_auto_updates.is_empty());
    assert_eq!(failed.auto_updates[0].state, "failed");
    let recovered = market.refresh(gw, Some(&h.source_id)).await.unwrap();
    assert_eq!(recovered.auto_updates[0].state, "up_to_date");
    let batch = market
        .reserve_evaluation(&evaluated.sources)
        .await
        .unwrap()
        .unwrap();
    late.state = "preparing".into();
    assert!(
        market
            .save_automatic_status(gw, &late, &revision, &batch)
            .await
            .unwrap()
    );
    gw.vendor_plugins.uninstall(gw, VENDOR).await.unwrap();
    assert!(
        gw.storage
            .settings()
            .get(&crate::plugin::store::status_key(VENDOR))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !market
            .save_automatic_status(gw, &late, &revision, &batch)
            .await
            .unwrap()
    );
    market
        .patch_source(gw, super::OFFICIAL_SOURCE_ID, None, None, Some(true))
        .await
        .unwrap();
    market.refresh(gw, Some(&h.source_id)).await.unwrap();
    h.install().await;
    assert_eq!(h.version().await, "1.0.0");
    late.state = "failed".into();
    assert!(
        !market
            .save_automatic_status(gw, &late, &revision, &batch)
            .await
            .unwrap()
    );
    for node in [gw, &other] {
        let view = node.marketplace.view(node).await.unwrap();
        assert!(view.pending_auto_updates.is_empty());
        assert!(view.auto_updates.is_empty());
    }
    gw.vendor_plugins.uninstall(gw, VENDOR).await.unwrap();
}

#[tokio::test]
async fn memory_shared_queue_and_reinstall() {
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    Box::pin(shared_queue_and_reinstall(storage.clone(), storage)).await;
}

#[tokio::test]
async fn sqlite_sync_and_terminal_write_failures_close_only_the_owned_batch() -> anyhow::Result<()>
{
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let h = Harness::with_storage(
        "v1",
        Arc::new(crate::storage::SqliteStorage::from_pool(pool.clone())),
    )
    .await;
    h.set_auto_update(true).await;
    let view = h.settled().await;
    let market = &h.gateway.marketplace;
    let old = market.reserve_evaluation(&view.sources).await?;
    let current = market.reserve_evaluation(&view.sources).await?;
    // 非 UTF-8 的描述符使同步安装列表失败，但不影响读取批次和来源。
    let mut tx = pool.begin_write().await?;
    let descriptor: String = sqlx::query_scalar(
        "SELECT descriptor FROM vendor_plugins WHERE vendor_id='fixture.lifecycle'",
    )
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE vendor_plugins SET descriptor=CAST(x'FF' AS TEXT) WHERE vendor_id='fixture.lifecycle'").execute(&mut *tx).await?;
    tx.commit().await?;
    assert!(market.evaluate_batch(&h.gateway, old).await.is_err());
    assert_eq!(
        market.view(&h.gateway).await?.pending_auto_updates,
        ["fixture.lifecycle"]
    );
    assert!(market.evaluate_batch(&h.gateway, current).await.is_err());
    let failed = market.view(&h.gateway).await?;
    assert!(failed.pending_auto_updates.is_empty());
    assert_eq!(failed.auto_updates[0].state, "failed");
    let mut tx = pool.begin_write().await?;
    sqlx::query("UPDATE vendor_plugins SET descriptor=$1 WHERE vendor_id='fixture.lifecycle'")
        .bind(descriptor)
        .execute(&mut *tx)
        .await?;
    sqlx::query("CREATE TRIGGER reject_terminal BEFORE INSERT ON settings WHEN NEW.name='vendor_plugin_auto_update_status:fixture.lifecycle' BEGIN SELECT RAISE(ABORT,'terminal write rejected'); END").execute(&mut *tx).await?;
    tx.commit().await?;
    let batch = market.reserve_evaluation(&view.sources).await?;
    assert!(market.evaluate_batch(&h.gateway, batch).await.is_err());
    let failed = market.view(&h.gateway).await?;
    assert!(failed.pending_auto_updates.is_empty());
    assert_eq!(failed.auto_updates[0].state, "failed");
    Ok(())
}

#[tokio::test]
async fn sqlite_shared_queue_and_reinstall() {
    let pool = crate::test_support::migrated_sqlite_pool().await.unwrap();
    let node = || Arc::new(crate::storage::SqliteStorage::from_pool(pool.clone())) as DynStorage;
    Box::pin(shared_queue_and_reinstall(node(), node())).await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL DB_URL and STRAVIA_TEST_REDIS_URL"]
async fn postgres_reservation_distinguishes_statement_and_commit_failure() -> anyhow::Result<()> {
    let isolated = stravia_core_test_support::Pg18V2TestDb::clone_from_admin_url(
        &std::env::var("DB_URL")?,
        &[],
    )
    .await?;
    let pool = &sqlx::PgPool::from_native(isolated.pool().primary().clone());
    let h = Harness::with_storage(
        "v1",
        Arc::new(crate::storage::pg18::Pg18DomainStore::new(
            isolated.pool().clone(),
        )),
    )
    .await;
    h.set_auto_update(true).await;
    h.settled().await;
    // 同一写入先在语句内失败，再延迟至 COMMIT 才失败。后者不能向 HTTP 调用者承诺未提交。
    sqlx::raw_sql("CREATE FUNCTION reject_queue() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'queue rejected'; END $$;
        CREATE TRIGGER reject_now BEFORE UPDATE ON settings FOR EACH ROW
        WHEN (NEW.name='vendor_plugin_auto_update_status:batch:fixture.lifecycle') EXECUTE FUNCTION reject_queue();")
        .execute(pool).await?;
    let refresh = || {
        h.gateway
            .marketplace
            .refresh(&h.gateway, Some(&h.source_id))
    };
    assert_eq!(refresh().await.unwrap_err().code, "network");
    sqlx::raw_sql("DROP TRIGGER reject_now ON settings;
        CREATE CONSTRAINT TRIGGER reject_on_commit AFTER UPDATE ON settings DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
        WHEN (NEW.name='vendor_plugin_auto_update_status:batch:fixture.lifecycle') EXECUTE FUNCTION reject_queue();")
        .execute(pool).await?;
    assert_eq!(refresh().await.unwrap_err().code, "unknown");
    drop(h);
    isolated.cleanup().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL DB_URL and STRAVIA_TEST_REDIS_URL"]
async fn postgres_shared_queue_and_reinstall() -> anyhow::Result<()> {
    let url = std::env::var("DB_URL")?;
    let isolated = stravia_core_test_support::Pg18V2TestDb::clone_from_admin_url(&url, &[]).await?;
    // 逐行观察真实卸载事务。删除状态时批次键必须已经消失，不能依赖索引扫描顺序。
    sqlx::raw_sql("CREATE FUNCTION check_batch_first() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF OLD.name='vendor_plugin_auto_update_status:fixture.lifecycle' AND EXISTS (
                SELECT 1 FROM settings WHERE name='vendor_plugin_auto_update_status:batch:fixture.lifecycle' AND value <> 'failed'
            ) THEN RAISE EXCEPTION 'status deleted before batch'; END IF;
            RETURN OLD;
        END $$;
        CREATE TRIGGER check_batch_first BEFORE DELETE ON settings FOR EACH ROW EXECUTE FUNCTION check_batch_first();")
        .execute(isolated.pool().primary()).await?;
    let node = || {
        Arc::new(crate::storage::pg18::Pg18DomainStore::new(
            isolated.pool().clone(),
        )) as DynStorage
    };
    Box::pin(shared_queue_and_reinstall(node(), node())).await;
    isolated.cleanup().await
}

#[tokio::test]
async fn source_switch_defaults_off_and_only_governs_its_own_source() {
    let h = Harness::new("v1").await;
    let market = &h.gateway.marketplace;
    let sources = market.list_sources().await.unwrap();
    let source = sources
        .iter()
        .find(|source| source.id == h.source_id)
        .unwrap();
    assert!(!source.auto_update);
    let downloads = h.downloads().await;
    // 另一个来源开启开关，不会替本来源的安装授权。
    market
        .patch_source(
            &h.gateway,
            super::OFFICIAL_SOURCE_ID,
            None,
            None,
            Some(true),
        )
        .await
        .unwrap();
    let view = h.update("v2", false).await;
    assert_eq!(h.version().await, "1.0.0");
    assert!(view.auto_updates.is_empty());
    assert_eq!(h.downloads().await, downloads);

    let view = h.update("v2", true).await;
    assert_eq!(h.version().await, "2.0.0");
    assert_eq!(h.downloads().await, downloads + 1);
    let status = view
        .auto_updates
        .iter()
        .find(|status| status.vendor_id == "fixture.lifecycle")
        .unwrap();
    assert_eq!(status.state, "up_to_date");

    // 关闭开关即隐藏状态；来源视图如实反映开关值。
    h.set_auto_update(false).await;
    let view = market.view(&h.gateway).await.unwrap();
    assert!(view.auto_updates.is_empty());
    assert!(
        !view
            .sources
            .iter()
            .find(|source| source.id == h.source_id)
            .unwrap()
            .auto_update
    );
}

#[tokio::test]
async fn equivalent_effective_origin_can_update_across_plugin_major_versions() {
    let h = Harness::new("network-v1").await;
    h.update("network-same", true).await;
    assert_eq!(h.version().await, "2.0.0");
}

#[tokio::test]
async fn expanded_or_unprovable_origins_require_manual_confirmation_without_losing_preview_access()
{
    for (initial, target) in [
        ("network-v1", "network-origin"),
        ("network-v1", "network-port"),
        ("network-v1", "network-scheme"),
        ("network-v1", "network-regex"),
        ("network-pattern-v1", "network-pattern-wider"),
        ("network-pattern-v1", "network-pattern-change"),
    ] {
        let h = Harness::new(initial).await;
        let view = h.update(target, true).await;
        assert_eq!(h.version().await, "1.0.0", "{target}");
        let status = view
            .auto_updates
            .iter()
            .find(|status| status.vendor_id == "fixture.lifecycle")
            .unwrap();
        assert_eq!(status.state, "manual_required", "{target}");
        assert_eq!(
            status.reason.as_ref().unwrap().code,
            "network_permission_expansion"
        );
        let release = &view
            .entries
            .iter()
            .find(|entry| entry.source_id == h.source_id)
            .unwrap()
            .releases[0];
        h.gateway
            .marketplace
            .preview_install(
                &h.gateway,
                "admin",
                PreviewInstallRequest {
                    source_id: h.source_id.clone(),
                    release_id: release.release_id,
                    vendor_id: release.catalog.vendor_id.clone(),
                    version: release.catalog.version.clone(),
                    catalog_sha256: release.catalog_sha256.clone(),
                },
                None,
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn deterministic_real_component_rejection_preserves_old_install_and_avoids_repeated_downloads()
 {
    let h = Harness::new("v1").await;
    let view = h.update("host-incompatible", true).await;
    assert_eq!(h.version().await, "1.0.0");
    assert_eq!(view.auto_updates[0].state, "host_incompatible");
    let downloads = h.source.downloads.load(Ordering::SeqCst);
    h.gateway
        .marketplace
        .refresh(&h.gateway, Some(&h.source_id))
        .await
        .unwrap();
    assert_eq!(h.source.downloads.load(Ordering::SeqCst), downloads);
    assert_eq!(h.version().await, "1.0.0");
}

#[tokio::test]
async fn full_manual_preview_quota_does_not_prevent_an_authorized_automatic_update() {
    let h = Harness::new("v1").await;
    *h.source.selected.write() = "v2".into();
    let market: &PluginMarketplace = &h.gateway.marketplace;
    let view = market
        .refresh(&h.gateway, Some(&h.source_id))
        .await
        .unwrap();
    let release = &view
        .entries
        .iter()
        .find(|entry| entry.source_id == h.source_id)
        .unwrap()
        .releases[0];
    let mut previews = Vec::new();
    for _ in 0..8 {
        previews.push(
            market
                .preview_install(
                    &h.gateway,
                    "admin",
                    PreviewInstallRequest {
                        source_id: h.source_id.clone(),
                        release_id: release.release_id,
                        vendor_id: release.catalog.vendor_id.clone(),
                        version: release.catalog.version.clone(),
                        catalog_sha256: release.catalog_sha256.clone(),
                    },
                    None,
                )
                .await
                .unwrap(),
        );
    }
    h.update("v2", true).await;
    assert_eq!(h.version().await, "2.0.0");
    assert!(
        h.gateway
            .admin()
            .confirm_vendor_plugin(ConfirmPluginUpdate {
                preview_id: previews.remove(0).id,
                allow_data_discard: false
            })
            .await
            .is_err()
    );
}
