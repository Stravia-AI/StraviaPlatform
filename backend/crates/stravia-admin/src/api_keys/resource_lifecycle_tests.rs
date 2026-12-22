use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::GatewayAdminExt;
use crate::identity::{AdminPrincipal, SingleAdminAuthorizer};
use stravia_core::config::{GatewayConfig, StorageBackendKind};
use stravia_core::db::models::UpdateApiKey;
use stravia_core::resource_lifecycle::ResourceLifecycleHook;
use stravia_core::storage::DynStorage;
use stravia_core::{Gateway, GatewayExtensionFactory, GatewayExtensions};
use tokio::sync::{Notify, mpsc};

struct Factory {
    events: mpsc::UnboundedSender<(String, Option<bool>)>,
    resume: Arc<Notify>,
    fail_history: Arc<AtomicBool>,
}

struct Observer {
    storage: DynStorage,
    events: mpsc::UnboundedSender<(String, Option<bool>)>,
    resume: Arc<Notify>,
    fail_history: Arc<AtomicBool>,
}

impl GatewayExtensionFactory for Factory {
    fn build_extensions(&self, gateway: &Gateway) -> GatewayExtensions {
        GatewayExtensions {
            resource_lifecycle_hook: Some(Arc::new(Observer {
                storage: Arc::clone(&gateway.storage),
                events: self.events.clone(),
                resume: Arc::clone(&self.resume),
                fail_history: Arc::clone(&self.fail_history),
            })),
            ..Default::default()
        }
    }
}

impl Observer {
    async fn report(&self, id: &str) -> anyhow::Result<()> {
        let key = self.storage.auth().unwrap().find_api_key_by_id(id).await?;
        self.events
            .send((id.into(), key.map(|key| key.is_enabled)))?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl ResourceLifecycleHook for Observer {
    async fn key_disabled(&self, id: &str) -> anyhow::Result<()> {
        self.report(id).await?;
        self.resume.notified().await;
        self.report(id).await?;
        anyhow::bail!("disable cleanup failed")
    }

    async fn key_deleted(&self, id: &str) -> anyhow::Result<()> {
        self.report(id).await?;
        anyhow::bail!("delete cleanup failed")
    }

    async fn history_released(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.fail_history.load(Ordering::SeqCst), "cleanup pending");
        Ok(())
    }
}

async fn exercise(mut config: GatewayConfig) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    config.data_dir = dir.path().into();
    let (events, mut observed) = mpsc::unbounded_channel();
    let resume = Arc::new(Notify::new());
    let fail_history = Arc::new(AtomicBool::new(false));
    let factory = Arc::new(Factory {
        events,
        resume: Arc::clone(&resume),
        fail_history: Arc::clone(&fail_history),
    });
    let gateway = if config.storage.backend == StorageBackendKind::Postgres {
        Gateway::prepare(config)
            .await?
            .start_with_extensions(Some(factory))
            .await?
    } else {
        Gateway::builder(config)
            .extension_factory(factory)
            .build()
            .await?
    };
    let admin = gateway.admin();
    let key = admin
        .create_api_key(serde_json::from_value(
            serde_json::json!({"name": "revocable"}),
        )?)
        .await?;
    let id = key.id.as_str();
    let auth = gateway.storage.auth().unwrap();
    assert!(auth.find_api_key_by_id(id).await?.unwrap().is_enabled);
    let enabled = |value| UpdateApiKey {
        is_enabled: Some(value),
        ..Default::default()
    };
    let principal = AdminPrincipal {
        user_id: "owner".into(),
        session_id: "session".into(),
        username: None,
        roles: vec!["admin".into()],
        project_scopes: None,
    };
    admin.delete_api_key("anonymous").await?;
    assert!(
        admin
            .delete_scoped_api_key(id, Some("other"), None)
            .await
            .is_err()
    );
    assert!(observed.try_recv().is_err());

    // 旧授权已失效，但回调尚未完成。管理端断开不能让重新启用越过撤销。
    let mut disable = Box::pin(admin.update_scoped_api_key(
        &principal,
        &SingleAdminAuthorizer,
        id,
        Some(&key.project_id),
        enabled(false),
    ));
    tokio::select! {
        event = observed.recv() => assert_eq!(event, Some((id.into(), Some(false)))),
        _ = &mut disable => panic!("disable returned before cancellation finished"),
    }
    drop(disable);
    let mut enable = Box::pin(admin.update_api_key(id, enabled(true)));
    assert!(futures::poll!(&mut enable).is_pending());
    assert!(!auth.find_api_key_by_id(id).await?.unwrap().is_enabled);
    resume.notify_one();
    assert!(enable.await?.is_enabled);
    assert_eq!(observed.try_recv()?, (id.into(), Some(false)));

    resume.notify_one();
    let error = admin.update_api_key(id, enabled(false)).await.unwrap_err();
    assert!(error.is::<crate::OperationCommitted>());
    assert!(format!("{error:#}").contains("disable cleanup failed"));
    for _ in 0..2 {
        assert_eq!(observed.try_recv()?, (id.into(), Some(false)));
    }
    assert!(!admin.get_api_key(id).await?.is_enabled);
    let error = admin
        .delete_scoped_api_key(id, Some(&key.project_id), None)
        .await
        .unwrap_err();
    assert!(error.is::<crate::OperationCommitted>());
    assert!(format!("{error:#}").contains("delete cleanup failed"));
    assert_eq!(observed.try_recv()?, (id.into(), None));
    assert!(auth.find_api_key_by_id(id).await?.is_none());
    admin.delete_api_key(id).await?;
    assert!(observed.try_recv().is_err());

    fail_history.store(true, Ordering::SeqCst);
    let clear = admin.clear_observation_history().await.unwrap_err();
    let expire = admin
        .set_setting("log_retention_days", "2")
        .await
        .unwrap_err();
    for error in [clear, expire] {
        assert!(format!("{error:#}").contains("cleanup pending"));
    }
    fail_history.store(false, Ordering::SeqCst);
    admin.clear_observation_history().await?;
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sqlite_revocation_and_history_cleanup() -> anyhow::Result<()> {
    exercise(GatewayConfig::default()).await
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL and STRAVIA_TEST_REDIS_URL"]
async fn postgres_revocation_and_history_cleanup() -> anyhow::Result<()> {
    let isolated = stravia_core::test_support::IsolatedPostgresSchema::connect_latest(
        &std::env::var("STRAVIA_TEST_POSTGRES_URL")?,
        "resource_lifecycle",
        4,
    )
    .await?;
    let mut config = GatewayConfig::default();
    config.storage.backend = StorageBackendKind::Postgres;
    config.storage.postgres.url = Some(isolated.isolated_url()?);
    config.cache.redis_url = Some(std::env::var("STRAVIA_TEST_REDIS_URL")?);
    let result = tokio::spawn(exercise(config)).await;
    isolated.close().await?;
    result?
}
