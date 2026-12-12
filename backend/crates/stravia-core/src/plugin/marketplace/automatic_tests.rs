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
}

impl SignedSource {
    fn file(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.directory.join(&*self.selected.read()).join(name)).unwrap()
    }
}

async fn source(State(source): State<Arc<SignedSource>>, uri: Uri) -> Response {
    let path = uri.path();
    if path.ends_with("/releases") {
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

impl Harness {
    async fn new(initial: &str) -> Self {
        let source_state = Arc::new(SignedSource {
            directory: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../target/vendor-test-fixtures/marketplace"),
            selected: RwLock::new(initial.into()),
            repository_id: 424242,
            downloads: AtomicUsize::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .fallback(get(source))
            .with_state(Arc::clone(&source_state));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
        let gateway = Gateway::from_storage(
            GatewayConfig {
                data_dir: directory.path().to_owned(),
                test_plugin_marketplace_url: Some(url),
                ..Default::default()
            },
            storage,
        )
        .await
        .unwrap();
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
        let view = market.refresh(&gateway, Some(&source_id)).await.unwrap();
        let release = &view
            .entries
            .iter()
            .find(|entry| entry.source_id == source_id)
            .unwrap()
            .releases[0];
        let preview = market
            .preview_install(
                &gateway,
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
        Self {
            gateway,
            source: source_state,
            source_id,
            _directory: directory,
            server,
        }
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
        view.sources
            .iter()
            .find(|source| source.id == h.source_id)
            .unwrap()
            .auto_update
            == false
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
