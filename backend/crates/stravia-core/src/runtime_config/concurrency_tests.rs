use super::*;
use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Notify;

struct ControlledStorage {
    source: DynStorage,
    settings_reads: AtomicUsize,
    pause_read: AtomicBool,
    pause_write: AtomicBool,
    pause_project_read: AtomicBool,
    pause_bound_read: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl ControlledStorage {
    fn new(source: DynStorage) -> Self {
        Self {
            source,
            settings_reads: AtomicUsize::new(0),
            pause_read: AtomicBool::new(false),
            pause_write: AtomicBool::new(false),
            pause_project_read: AtomicBool::new(false),
            pause_bound_read: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
        }
    }

    async fn reached(&self) -> anyhow::Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.entered.notified()).await?;
        Ok(())
    }
}

#[async_trait]
impl SettingsStore for ControlledStorage {
    async fn publish_revision(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        changes: &[(&str, &str)],
    ) -> anyhow::Result<bool> {
        self.source
            .settings()
            .publish_revision(key, expected, value, changes)
            .await
    }

    async fn compare_and_set(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        companion: Option<(&str, Option<&str>)>,
    ) -> anyhow::Result<bool> {
        self.source
            .settings()
            .compare_and_set(key, expected, value, companion)
            .await
    }

    async fn get_or_insert(&self, key: &str, value: &str) -> anyhow::Result<String> {
        self.source.settings().get_or_insert(key, value).await
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.settings_reads.fetch_add(1, Ordering::Relaxed);
        let value = self.source.settings().get(key).await?;
        if self.pause_read.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(value)
    }

    async fn set(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.source.settings().set(key, value).await?;
        if self.pause_write.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
}

#[async_trait]
impl AuthAccessStore for ControlledStorage {
    async fn find_api_key(&self, raw_key: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        self.source
            .auth()
            .expect("auth")
            .find_api_key(raw_key)
            .await
    }

    async fn find_api_key_by_id(&self, id: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        self.source
            .auth()
            .expect("auth")
            .find_api_key_by_id(id)
            .await
    }

    async fn find_project_by_id(&self, id: &str) -> anyhow::Result<Option<ProjectAccessRecord>> {
        let value = self
            .source
            .auth()
            .expect("auth")
            .find_project_by_id(id)
            .await?;
        if self.pause_project_read.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(value)
    }

    async fn model_access_allowed(&self, api_key_id: &str, model_id: &str) -> anyhow::Result<bool> {
        self.source
            .auth()
            .expect("auth")
            .model_access_allowed(api_key_id, model_id)
            .await
    }

    async fn list_bound_model_ids(&self, api_key_id: &str) -> anyhow::Result<Vec<String>> {
        let value = self
            .source
            .auth()
            .expect("auth")
            .list_bound_model_ids(api_key_id)
            .await?;
        if self.pause_bound_read.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(value)
    }
}

impl stravia_worker::WorkerStorage for ControlledStorage {
    fn settings(&self) -> &dyn SettingsStore {
        self
    }
    fn workers(&self) -> &dyn crate::storage::WorkerStore {
        self.source.workers()
    }
}

impl Storage for ControlledStorage {
    fn prompt_admissions(&self) -> Arc<dyn crate::storage::PromptAdmissionStore> {
        self.source.prompt_admissions()
    }
    fn vendor_plugins(&self) -> &PluginStore {
        self.source.vendor_plugins()
    }
    fn providers(&self) -> &dyn ProviderStore {
        self.source.providers()
    }
    fn routes(&self) -> &dyn RouteStore {
        self.source.routes()
    }
    fn fingerprints(&self) -> &dyn crate::storage::FingerprintStore {
        self.source.fingerprints()
    }
    fn provider_models(&self) -> &dyn ProviderModelStore {
        self.source.provider_models()
    }
    fn audio_transcript_derivatives(&self) -> &dyn crate::storage::AudioTranscriptDerivativeStore {
        self.source.audio_transcript_derivatives()
    }
    fn money(&self) -> &dyn crate::storage::traits::MoneyStore {
        self.source.money()
    }
    fn projects(&self) -> Option<&dyn ProjectStore> {
        self.source.projects()
    }
    fn api_keys(&self) -> Option<&dyn ApiKeyStore> {
        self.source.api_keys()
    }
    fn auth(&self) -> Option<&dyn AuthAccessStore> {
        self.source.auth().map(|_| self as &dyn AuthAccessStore)
    }
    fn usage_stats(&self) -> &dyn UsageStatsStore {
        self.source.usage_stats()
    }
    fn oauth_credentials(&self) -> &dyn OAuthCredentialStore {
        self.source.oauth_credentials()
    }
    fn bootstrap(&self) -> &dyn StorageBootstrap {
        self.source.bootstrap()
    }
}

#[tokio::test]
async fn feature_settings_reuse_misses_and_refresh_after_writes() -> anyhow::Result<()> {
    use crate::media::stt_bridge::{load_audio_config, save_audio_config};
    use stravia_media::{AudioUnderstandingConfig, AudioUnderstandingMode};
    use stravia_web_search::{SettingsWebSearchConfigStore, WebSearchConfig, WebSearchConfigStore};

    let (_directory, _pool, source) = super::tests::source().await?;
    let controlled = Arc::new(ControlledStorage::new(source));
    let config = RuntimeConfig::attach(controlled.clone()).await?;
    let search = SettingsWebSearchConfigStore::new(Arc::new(
        crate::web_search::host::SearchSettings(config.clone()),
    ));
    let reads = || controlled.settings_reads.load(Ordering::Relaxed);
    let initial = search.load().await?;
    let before = reads();
    assert_eq!(search.load().await?, initial);
    assert_eq!(reads(), before);

    let updated = WebSearchConfig {
        revision: initial.revision + 1,
        ..initial
    };
    search.save(&updated).await?;
    assert_eq!(search.load().await?, updated);
    let before = reads();
    assert_eq!(search.load().await?, updated);
    assert_eq!(reads(), before);

    let audio = AudioUnderstandingConfig {
        mode: AudioUnderstandingMode::SttBridge,
        stt_route_id: Some("speech-route".into()),
        ..Default::default()
    };
    save_audio_config(&config, &audio).await?;
    assert_eq!(load_audio_config(&config).await?, audio);
    let before = reads();
    assert_eq!(load_audio_config(&config).await?, audio);
    assert_eq!(reads(), before);

    let display = crate::Gateway::PLATFORM_TOOL_DISPLAY_SETTING_KEY;
    assert_eq!(config.settings().get(display).await?, None);
    let before = reads();
    assert_eq!(config.settings().get(display).await?, None);
    assert_eq!(reads(), before);
    assert_eq!(
        config.settings().get_or_insert(display, "off").await?,
        "off"
    );
    assert_eq!(
        config.settings().get(display).await?.as_deref(),
        Some("off")
    );

    let generation = crate::media_generation::config::SETTINGS_KEY;
    let enabled = r#"{"image":{"enabled":true}}"#;
    config.settings().set(generation, enabled).await?;
    assert_eq!(
        config.settings().get(generation).await?.as_deref(),
        Some(enabled)
    );
    let before = reads();
    assert_eq!(
        config.settings().get(generation).await?.as_deref(),
        Some(enabled)
    );
    assert_eq!(reads(), before);
    Ok(())
}

#[tokio::test]
async fn sensitive_settings_always_consult_authoritative_storage() -> anyhow::Result<()> {
    let (_directory, _pool, source) = super::tests::source().await?;
    let config = RuntimeConfig::attach(source.clone()).await?;
    for key in [
        "artifact_settings",
        stravia_credential_protection::SETTING_KEY,
    ] {
        source.settings().set(key, "first").await?;
        assert_eq!(config.settings().get(key).await?.as_deref(), Some("first"));
        source.settings().set(key, "second").await?;
        assert_eq!(config.settings().get(key).await?.as_deref(), Some("second"));
    }
    Ok(())
}

#[tokio::test]
async fn old_read_cannot_repopulate_after_a_committed_write() -> anyhow::Result<()> {
    let (_directory, _pool, source) = super::tests::source().await?;
    let controlled = Arc::new(ControlledStorage::new(source));
    let config = RuntimeConfig::attach(controlled.clone()).await?;
    let key = crate::outbound_proxy::SETTINGS_KEY;
    config.settings().set(key, "old").await?;
    controlled.pause_read.store(true, Ordering::SeqCst);
    let reading = {
        let config = config.clone();
        tokio::spawn(async move { config.settings().get(key).await })
    };
    controlled.reached().await?;
    config.settings().set(key, "new").await?;
    controlled.release.notify_one();
    assert_eq!(reading.await??.as_deref(), Some("old"));
    assert_eq!(config.settings().get(key).await?.as_deref(), Some("new"));
    assert_eq!(config.settings().get(key).await?.as_deref(), Some("new"));
    Ok(())
}

#[tokio::test]
async fn cancelled_commit_does_not_freeze_an_unconfirmed_snapshot() -> anyhow::Result<()> {
    let (_directory, _pool, source) = super::tests::source().await?;
    let controlled = Arc::new(ControlledStorage::new(source.clone()));
    let config = RuntimeConfig::attach(controlled.clone()).await?;
    let key = crate::outbound_proxy::SETTINGS_KEY;
    config.settings().set(key, "old").await?;
    assert_eq!(config.settings().get(key).await?.as_deref(), Some("old"));
    controlled.pause_write.store(true, Ordering::SeqCst);
    let writing = {
        let config = config.clone();
        tokio::spawn(async move { config.settings().set(key, "committed").await })
    };
    controlled.reached().await?;
    writing.abort();
    assert!(writing.await.unwrap_err().is_cancelled());
    assert_eq!(
        config.settings().get(key).await?.as_deref(),
        Some("committed")
    );
    // 数据库执行结果未知时，后续读取不能重新固化一个可能早于迟到提交的值。
    source.settings().set(key, "authoritative").await?;
    assert_eq!(
        config.settings().get(key).await?.as_deref(),
        Some("authoritative")
    );
    Ok(())
}

#[tokio::test]
async fn concurrent_key_rebinding_cannot_grant_old_project_permissions() -> anyhow::Result<()> {
    use crate::db::models::{CreateApiKey, CreateProject, UpdateApiKey, UpdateProject};

    let (_directory, _pool, source) = super::tests::source().await?;
    let old = source
        .projects()
        .expect("projects")
        .create(CreateProject {
            name: "old unrestricted project".into(),
            allow_all_models: Some(true),
            ..Default::default()
        })
        .await?;
    let new = source
        .projects()
        .expect("projects")
        .create(CreateProject {
            name: "new restricted project".into(),
            allow_all_models: Some(false),
            ..Default::default()
        })
        .await?;
    let key = source
        .api_keys()
        .expect("api keys")
        .create(
            None,
            CreateApiKey {
                name: "moving key".into(),
                project_id: Some(old.id.clone()),
                ..Default::default()
            },
        )
        .await?;
    let controlled = Arc::new(ControlledStorage::new(source));
    let config = RuntimeConfig::attach(controlled.clone()).await?;
    controlled.pause_project_read.store(true, Ordering::SeqCst);
    let reading = {
        let config = config.clone();
        let key_id = key.id.clone();
        tokio::spawn(async move {
            config
                .auth()
                .expect("auth")
                .model_access_allowed(&key_id, "unbound-model")
                .await
        })
    };
    controlled.reached().await?;
    config
        .api_keys()
        .expect("api keys")
        .update(
            &key.id,
            UpdateApiKey {
                project_id: Some(new.id.clone()),
                ..Default::default()
            },
        )
        .await?;
    config
        .projects()
        .expect("projects")
        .update(
            &old.id,
            UpdateProject {
                allow_all_models: Some(false),
                ..Default::default()
            },
        )
        .await?;
    controlled.release.notify_one();
    assert!(!reading.await??);

    let auth = config.auth().expect("auth");
    assert_eq!(
        auth.find_api_key(&key.token).await?.unwrap().project_id,
        new.id
    );
    assert_eq!(
        auth.find_api_key_by_id(&key.id).await?.unwrap().project_id,
        new.id
    );
    assert!(
        !auth
            .find_project_by_id(&old.id)
            .await?
            .unwrap()
            .allow_all_models
    );
    assert!(!auth.model_access_allowed(&key.id, "unbound-model").await?);
    Ok(())
}

#[tokio::test]
async fn concurrent_project_model_changes_do_not_freeze_old_permissions() -> anyhow::Result<()> {
    use crate::db::models::{CreateApiKey, CreateProject, UpdateProject};

    let (_directory, _pool, source) = super::tests::source().await?;
    let controlled = Arc::new(ControlledStorage::new(source));
    let config = RuntimeConfig::attach(controlled.clone()).await?;
    let route_id = super::tests::auth_route(&config).await?;
    let projects = config.projects().expect("projects");
    let auth = config.auth().expect("auth");
    let project = projects
        .create(CreateProject {
            name: "changing model scope".into(),
            allow_all_models: Some(false),
            model_ids: vec![route_id.clone()],
            ..Default::default()
        })
        .await?;
    let key = config
        .api_keys()
        .expect("api keys")
        .create(
            None,
            CreateApiKey {
                name: "restricted key".into(),
                project_id: Some(project.id.clone()),
                ..Default::default()
            },
        )
        .await?;

    auth.find_api_key(&key.token).await?.expect("key");
    controlled.pause_bound_read.store(true, Ordering::SeqCst);
    let listing = {
        let config = config.clone();
        let key_id = key.id.clone();
        tokio::spawn(async move {
            config
                .auth()
                .expect("auth")
                .list_bound_model_ids(&key_id)
                .await
        })
    };
    controlled.reached().await?;
    projects
        .update(
            &project.id,
            UpdateProject {
                model_ids: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await?;
    controlled.release.notify_one();
    // The in-flight read may finish with its old snapshot, but cannot freeze it.
    assert_eq!(listing.await??, vec![route_id.clone()]);
    assert!(auth.list_bound_model_ids(&key.id).await?.is_empty());
    assert!(!auth.model_access_allowed(&key.id, &route_id).await?);

    projects
        .update(
            &project.id,
            UpdateProject {
                model_ids: Some(vec![route_id.clone()]),
                ..Default::default()
            },
        )
        .await?;
    controlled.pause_bound_read.store(true, Ordering::SeqCst);
    let checking = {
        let config = config.clone();
        let key_id = key.id.clone();
        let route_id = route_id.clone();
        tokio::spawn(async move {
            config
                .auth()
                .expect("auth")
                .model_access_allowed(&key_id, &route_id)
                .await
        })
    };
    controlled.reached().await?;
    projects
        .update(
            &project.id,
            UpdateProject {
                model_ids: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await?;
    controlled.release.notify_one();
    assert!(!checking.await??);
    assert!(auth.list_bound_model_ids(&key.id).await?.is_empty());
    Ok(())
}
