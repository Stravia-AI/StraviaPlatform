use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::db::models::{
    ApiKeyStats, ApiKeyWithBindings, CreateApiKey, CreateProject, CreateProviderRecord,
    CreateWebProvider, ModelStats, OAuthCredential, ProjectStats, ProjectWithBindings, Provider,
    ProviderCredentialVersion, ProviderStats, PutRoute, RouteConfig, StatsFilter, StatsOverview,
    StatsSeries, StatsWindow, UpdateApiKey, UpdateProject, UpdateProvider, UpdateWebProvider,
    UpsertOAuthCredential, UpstreamModelBreakdownRow, WebAccessSettings, WebProvider, WorkerStats,
};

use crate::pricing::{Amount, CostBasis, CurrencyKind, CustomCurrency, SubscriptionPeriod};
use crate::provider_models::{
    ModelChangePage, ModelChangeQuery, ModelChangeRecord, NewProviderModelRecord,
    ProviderModelCounts, ProviderModelMutation, ProviderModelReconciliation, ProviderModelRecord,
    ProviderModelRestore, ProviderModelSelectionPolicy, ProviderModelSyncState,
    ProviderModelSyncSummary, ProviderModelThinkingMapValidator, RestoreProviderModel,
    model_id_match_key,
};
use rust_decimal::Decimal;

#[derive(Debug, Clone)]
pub struct ProviderTestResult {
    pub success: bool,
    pub tested_at: String,
}

/// Conditional write-back for an explicit Provider connection check.
/// `credentials_verified` is the plugin's explicit authentication evidence:
/// only a check that actually verified credentials may clear an invalid marker.
#[derive(Debug, Clone)]
pub struct ProviderConnectionCheckWrite {
    pub success: bool,
    pub credentials_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ApiKeyAccessRecord {
    pub id: String,
    pub name: String,
    pub project_id: String,
    /// 仅用于用户额度准入；共享密钥为 None，不影响私有数据隔离。
    pub owner_user_id: Option<String>,
    /// 同一用户跨项目的根请求上限；无上限或共享密钥时为 None。
    pub user_rpm_limit: Option<i32>,
    pub is_enabled: bool,
    pub expires_at: Option<String>,
    pub rpm_limit: Option<i32>,
    /// Display-currency nanos; `None` means unlimited.
    pub spend_limit_nanos: Option<i64>,
    pub transparent_injection_enabled: bool,
    /// Grants read-only recall of interactions recorded under `project_id`.
    pub history_recall_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectAccessRecord {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_enabled: bool,
    pub rpm_limit: Option<i32>,
    /// Display-currency nanos; `None` means unlimited.
    pub spend_limit_nanos: Option<i64>,
    pub allow_all_models: bool,
    pub feature_overrides_json: serde_json::Value,
}

#[derive(Debug, Clone)]
pub enum StorageBackend {
    Sqlite,
    Postgres,
}

#[derive(Debug, Clone)]
pub struct StorageHealth {
    pub backend: StorageBackend,
    pub can_connect: bool,
    pub schema_compatible: bool,
    pub writable: bool,
}

#[async_trait]
pub trait ProviderStore: Send + Sync {
    async fn list(&self) -> anyhow::Result<Vec<Provider>>;
    async fn get(&self, id: &str) -> anyhow::Result<Option<Provider>>;
    async fn create(&self, input: CreateProviderRecord) -> anyhow::Result<Provider>;
    async fn update(&self, id: &str, input: UpdateProvider) -> anyhow::Result<Provider>;
    /// 仅在连接代际仍匹配时，原子替换凭据、切换认证模式并恢复凭据健康状态。
    async fn bind_oauth(
        &self,
        id: &str,
        expected_revision: i64,
        input: UpsertOAuthCredential,
    ) -> anyhow::Result<Provider>;
    /// 原子移除连接、关联目标及由此失去所有启用目标的路由。调用方须先校验平台能力引用；存储失败返回错误。
    async fn delete(&self, id: &str) -> anyhow::Result<()>;
    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool>;
    /// Conditional on the credential generation captured when the check started.
    /// Returns false when a newer credential/configuration generation won, so a
    /// late check can never overwrite fresher evidence.
    async fn record_test_result(
        &self,
        provider_id: &str,
        expected: ProviderCredentialVersion,
        result: ProviderConnectionCheckWrite,
    ) -> anyhow::Result<bool>;
    /// ADR-0073 条件写：仅当凭据代际未变时将 Provider 标记为凭据失效。
    /// 返回 true 表示已标记；代际不匹配（凭据已被新证据替换）返回 false。
    /// 写失败由调用方记 `tracing::warn!`，不改变原请求结果。
    async fn mark_credential_invalid(
        &self,
        id: &str,
        expected: ProviderCredentialVersion,
    ) -> anyhow::Result<bool>;
    /// 新凭据证据出现时清除失效标记。Provider 更新与测试成功在各自写
    /// 路径内联处理；此方法用于不改 Provider 行的证据（OAuth 刷新成功）。
    async fn clear_credential_invalid(&self, id: &str) -> anyhow::Result<()>;
    /// 调度快照装配用：返回凭据失效的 Provider id 集合。
    async fn credential_invalid_provider_ids(&self) -> anyhow::Result<HashSet<String>>;
    async fn guarded_allowance_keys(&self, id: &str) -> anyhow::Result<Vec<String>>;
    async fn list_guarded_allowance_keys(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<HashMap<String, Vec<String>>> {
        let mut result = HashMap::new();
        for id in provider_ids {
            let keys = self.guarded_allowance_keys(id).await?;
            if !keys.is_empty() {
                result.insert(id.clone(), keys);
            }
        }
        Ok(result)
    }
    async fn replace_guarded_allowance_keys(&self, id: &str, keys: &[String])
    -> anyhow::Result<()>;
    async fn write_allowance_suspension(
        &self,
        id: &str,
        expected: ProviderCredentialVersion,
        state: &crate::db::models::AllowanceSuspensionState,
        expected_guarded_keys: &[String],
    ) -> anyhow::Result<bool>;
    async fn allowance_suspension(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<crate::db::models::AllowanceSuspensionState>>;
    async fn list_allowance_suspensions(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<HashMap<String, crate::db::models::AllowanceSuspensionState>> {
        let mut states = HashMap::with_capacity(provider_ids.len());
        for id in provider_ids {
            if let Some(state) = self.allowance_suspension(id).await? {
                states.insert(id.clone(), state);
            }
        }
        Ok(states)
    }
    /// Batch snapshot of Provider + exact upstream model suspensions, with Unix millisecond
    /// deadlines. Readers must compare every deadline with their current time, including
    /// cached snapshots. Storage errors propagate; this does not change Provider guards.
    async fn model_allowance_suspensions(
        &self,
    ) -> anyhow::Result<Arc<HashMap<String, HashMap<String, i64>>>>;
    /// Persist evidence for an existing Provider Model. Concurrent observations retain
    /// both the greatest deadline and the latest observation (Unix microseconds).
    /// Missing Provider Models and storage failures are errors.
    async fn record_model_allowance_suspension(
        &self,
        provider_id: &str,
        model_id: &str,
        observed_at_micros: i64,
        until_ms: i64,
    ) -> anyhow::Result<()>;
    /// Delete only evidence observed no later than the Unix-microsecond boundary.
    /// `None` selects all models of the Provider; missing rows are a no-op.
    /// Storage failures propagate and newer evidence is never removed.
    async fn clear_model_allowance_suspensions(
        &self,
        provider_id: &str,
        model_id: Option<&str>,
        observed_through_micros: i64,
    ) -> anyhow::Result<()>;
    /// 提交一次性权益之前，在单个存储快照中同时检查启用状态和凭据代际。
    async fn allowance_credentials_current(
        &self,
        _provider_id: &str,
        _expected: ProviderCredentialVersion,
        _connection_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("consistent allowance credential check is unsupported")
    }
    /// 自动恢复须与读取时的凭据代际一致；不支持条件写的后端不得退化为手动清除。
    async fn resume_model_allowance_suspensions(
        &self,
        _provider_id: &str,
        _expected: ProviderCredentialVersion,
        _connection_id: Option<&str>,
        _observed_through_micros: i64,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("conditional model allowance recovery is unsupported")
    }
    async fn allowance_suspended_provider_ids(&self) -> anyhow::Result<HashSet<String>>;
    /// ADR-0111 条件写：按 `providers.revision`、OAuth `connection_id` 与
    /// `started_at_micros > cleared_at_micros` 持久化账号挂起。
    async fn record_account_hold(
        &self,
        id: &str,
        evidence: &crate::db::models::ProviderAccountHoldEvidence,
    ) -> anyhow::Result<bool>;
    /// 显式额度验证成功时，原子解除早于探针开始时间的非申诉挂起。
    /// 返回是否已解除，未挂起不创建清除水位；存储错误向上传播。
    async fn resolve_verified_account_hold(
        &self,
        id: &str,
        started_at_micros: i64,
    ) -> anyhow::Result<bool>;
    /// ADR-0111：显式解除或手动复位账号挂起，推进 `cleared_at_micros` 防止
    /// 清除前启动的在途请求回写复活挂起。返回是否曾处于挂起态。
    async fn clear_account_hold(&self, id: &str, cleared_at_micros: i64) -> anyhow::Result<bool>;
    async fn account_hold(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<crate::db::models::ProviderAccountHoldState>>;
    async fn list_account_holds(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<HashMap<String, crate::db::models::ProviderAccountHoldState>> {
        let mut states = HashMap::with_capacity(provider_ids.len());
        for id in provider_ids {
            if let Some(state) = self.account_hold(id).await? {
                states.insert(id.clone(), state);
            }
        }
        Ok(states)
    }
    async fn account_held_provider_ids(&self) -> anyhow::Result<HashSet<String>>;
}

#[cfg(test)]
pub(crate) async fn verify_appeal_hold_storage_contract(
    providers: &dyn ProviderStore,
    provider: Provider,
) -> anyhow::Result<()> {
    use crate::db::models::{AccountHoldReason, ProviderAccountHoldEvidence};
    let id = &provider.id;
    let mut evidence = ProviderAccountHoldEvidence {
        provider_revision: provider.revision,
        oauth_connection_id: None,
        started_at_micros: 100,
        reason: AccountHoldReason::VerificationRequired,
        source_operation: "infer".into(),
        account_label: None,
        action_url: None,
        learn_more_url: None,
    };
    assert!(providers.record_account_hold(id, &evidence).await?);
    assert!(!providers.resolve_verified_account_hold(id, 99).await?);
    assert!(providers.resolve_verified_account_hold(id, 101).await?);
    evidence.reason = AccountHoldReason::AppealRequired;
    evidence.started_at_micros = 102;
    assert!(providers.record_account_hold(id, &evidence).await?);
    let held = providers.account_hold(id).await?;
    assert!(!providers.resolve_verified_account_hold(id, 103).await?);
    evidence.reason = AccountHoldReason::VerificationRequired;
    evidence.started_at_micros = 104;
    assert!(!providers.record_account_hold(id, &evidence).await?);
    assert!(
        providers
            .record_test_result(
                id,
                ProviderCredentialVersion {
                    provider_revision: provider.revision,
                    oauth_status_version: None,
                },
                ProviderConnectionCheckWrite {
                    success: true,
                    credentials_verified: true
                }
            )
            .await?
    );
    providers
        .update(
            id,
            UpdateProvider {
                api_key: Some(provider.api_key.clone()),
                vendor_options: Some(Default::default()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(providers.account_hold(id).await?, held);
    assert!(providers.account_held_provider_ids().await?.contains(id));
    providers
        .update(
            id,
            UpdateProvider {
                api_key: Some("different-fixture-key".into()),
                ..Default::default()
            },
        )
        .await?;
    assert!(!providers.account_held_provider_ids().await?.contains(id));
    Ok(())
}

#[cfg(test)]
pub(crate) async fn verify_model_allowance_suspension_storage_contract(
    providers: &dyn ProviderStore,
    storage: &dyn Storage,
    provider_id: &str,
    other_provider_id: &str,
) -> anyhow::Result<()> {
    let models = storage.provider_models();
    use crate::provider_models::{
        ProviderModelMetadata, ProviderModelPresence, ProviderModelSourceKind, SnapshotState,
    };
    for (id, model_id) in [
        (provider_id, "a"),
        (provider_id, "b"),
        (provider_id, "expired"),
        (other_provider_id, "a"),
    ] {
        models
            .create(
                NewProviderModelRecord {
                    provider_id: id.into(),
                    model_id: model_id.into(),
                    source_kind: ProviderModelSourceKind::Manual,
                    snapshot_state: SnapshotState::Unregistered,
                    source_metadata: None,
                    metadata_source_provider_id: None,
                    presence: ProviderModelPresence::Present,
                    selection_policy: ProviderModelSelectionPolicy::Auto,
                    metadata: ProviderModelMetadata::bare(model_id),
                },
                None,
            )
            .await?;
    }
    let until_ms = chrono::Utc::now().timestamp_millis() + 86_400_000;
    tokio::try_join!(
        providers.record_model_allowance_suspension(provider_id, "a", 10, until_ms + 100),
        providers.record_model_allowance_suspension(provider_id, "a", 30, until_ms),
        providers.record_model_allowance_suspension(provider_id, "a", 20, until_ms + 50),
    )?;
    providers
        .record_model_allowance_suspension(provider_id, "b", 10, until_ms)
        .await?;
    providers
        .record_model_allowance_suspension(provider_id, "expired", 40, 1)
        .await?;
    providers
        .record_model_allowance_suspension(other_provider_id, "a", 10, until_ms)
        .await?;
    assert!(
        providers
            .record_model_allowance_suspension(provider_id, "missing", 10, until_ms)
            .await
            .is_err()
    );
    assert!(
        providers
            .record_model_allowance_suspension("missing", "a", 10, until_ms)
            .await
            .is_err()
    );
    let provider = providers.get(provider_id).await?.unwrap();
    let version = ProviderCredentialVersion {
        provider_revision: provider.revision,
        oauth_status_version: None,
    };
    assert!(
        providers
            .allowance_credentials_current(provider_id, version, None)
            .await?
    );
    assert!(
        providers
            .resume_model_allowance_suspensions(provider_id, version, None, 20)
            .await?
    );
    let states = providers.model_allowance_suspensions().await?;
    assert_eq!(
        states[provider_id]["a"],
        until_ms + 100,
        "newest evidence retains the longest overlapping deadline"
    );
    assert!(!states[provider_id].contains_key("b"));
    assert!(!states[provider_id].contains_key("expired"));
    assert_eq!(states[other_provider_id]["a"], until_ms);
    tokio::try_join!(
        providers.clear_model_allowance_suspensions(provider_id, Some("a"), 30),
        providers.record_model_allowance_suspension(provider_id, "a", 40, until_ms + 100),
    )?;
    assert_eq!(
        providers.model_allowance_suspensions().await?[provider_id]["a"],
        until_ms + 100
    );
    providers
        .record_model_allowance_suspension(provider_id, "b", 40, until_ms)
        .await?;
    providers
        .clear_model_allowance_suspensions(provider_id, Some("b"), 40)
        .await?;
    assert_eq!(
        providers.model_allowance_suspensions().await?[provider_id]["a"],
        until_ms + 100
    );
    assert!(
        providers
            .guarded_allowance_keys(provider_id)
            .await?
            .is_empty()
    );
    assert!(
        !providers
            .allowance_suspended_provider_ids()
            .await?
            .contains(provider_id)
    );
    let bound = providers
        .bind_oauth(
            provider_id,
            provider.revision,
            UpsertOAuthCredential {
                driver_key: "fixture".into(),
                scheme: "oauth".into(),
                ..Default::default()
            },
        )
        .await?;
    let oauth = storage.oauth_credentials().get(provider_id).await?.unwrap();
    let current = ProviderCredentialVersion {
        provider_revision: bound.revision,
        oauth_status_version: Some(oauth.status_version),
    };
    let connection = Some(oauth.connection_id.as_str());
    for (expected, id) in [
        (version, None),
        (current, Some("other-connection")),
        (
            ProviderCredentialVersion {
                provider_revision: bound.revision - 1,
                ..current
            },
            connection,
        ),
        (
            ProviderCredentialVersion {
                oauth_status_version: Some(oauth.status_version + 1),
                ..current
            },
            connection,
        ),
    ] {
        assert!(
            !providers
                .allowance_credentials_current(provider_id, expected, id)
                .await?
        );
        assert!(
            !providers
                .resume_model_allowance_suspensions(provider_id, expected, id, 40)
                .await?
        );
    }
    assert!(
        providers
            .allowance_credentials_current(provider_id, current, connection)
            .await?
    );
    assert!(
        providers
            .resume_model_allowance_suspensions(provider_id, current, connection, 40)
            .await?
    );
    providers
        .record_model_allowance_suspension(provider_id, "a", 50, until_ms)
        .await?;
    assert!(models.delete_manual(provider_id, "a").await?);
    assert!(
        !providers
            .model_allowance_suspensions()
            .await?
            .contains_key(provider_id)
    );
    providers.delete(other_provider_id).await?;
    assert!(
        !providers
            .model_allowance_suspensions()
            .await?
            .contains_key(other_provider_id)
    );
    Ok(())
}

#[cfg(test)]
pub(crate) async fn verify_oauth_binding_generation(
    providers: &dyn ProviderStore,
    oauth: &dyn OAuthCredentialStore,
    id: &str,
) -> anyhow::Result<()> {
    let before = providers.get(id).await?.unwrap();
    let credential = |token: &str| UpsertOAuthCredential {
        driver_key: "fixture".into(),
        scheme: "oauth".into(),
        access_token: token.into(),
        ..Default::default()
    };
    let current = providers
        .update(
            id,
            UpdateProvider {
                name: Some("changed".into()),
                ..Default::default()
            },
        )
        .await?;
    assert!(
        providers
            .bind_oauth(id, before.revision, credential("stale"))
            .await
            .is_err()
    );
    assert!(oauth.get(id).await?.is_none());
    let (a, b) = tokio::join!(
        providers.bind_oauth(id, current.revision, credential("first")),
        providers.bind_oauth(id, current.revision, credential("second"))
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let saved = providers.get(id).await?.unwrap();
    assert_eq!(saved.name, "changed");
    assert_eq!(saved.auth_mode, "oauth");
    assert!(saved.api_key.is_empty());
    assert_eq!(saved.revision, current.revision + 1);
    assert_eq!(
        oauth.get(id).await?.unwrap().access_token,
        if a.is_ok() { "first" } else { "second" }
    );
    Ok(())
}

#[cfg(test)]
pub(crate) async fn verify_oauth_refresh_recovery_storage_contract(
    oauth: &dyn OAuthCredentialStore,
    provider_id: &str,
) -> anyhow::Result<()> {
    let input = |access_token: &str, refresh_token: &str| UpsertOAuthCredential {
        driver_key: "openai-codex".into(),
        scheme: "oauth".into(),
        access_token: access_token.into(),
        refresh_token: Some(refresh_token.into()),
        expires_at: Some("2000-01-01T00:00:00Z".into()),
        ..Default::default()
    };
    let original = oauth
        .upsert(provider_id, input("original-access", "original-refresh"))
        .await?;
    let lease = oauth
        .try_begin_refresh(provider_id, original.status_version)
        .await?
        .expect("connected credential can acquire a refresh lease");
    oauth
        .recover_stale_refreshing(Duration::from_secs(120))
        .await?;
    let active = oauth.get(provider_id).await?.expect("active credential");
    assert_eq!(active.status, "refreshing", "active lease is not stale");
    assert_eq!(active.status_version, lease.status_version);
    assert!(
        oauth
            .try_begin_refresh(provider_id, lease.status_version)
            .await?
            .is_none(),
        "an active refresh lease cannot be taken over"
    );
    assert!(
        !oauth
            .list_expiring(Duration::from_secs(300))
            .await?
            .iter()
            .any(|credential| credential.provider_id == provider_id)
    );
    assert!(
        oauth
            .fail_refresh(
                provider_id,
                lease.status_version,
                "temporary upstream failure"
            )
            .await?
    );
    let failed = oauth
        .get(provider_id)
        .await?
        .expect("credential is retained");
    assert_eq!(failed.status, "error");
    assert_eq!(failed.access_token, original.access_token);
    assert_eq!(failed.refresh_token, original.refresh_token);
    assert_eq!(failed.connection_id, original.connection_id);
    assert_eq!(
        failed.last_error.as_deref(),
        Some("temporary upstream failure")
    );
    assert!(
        oauth
            .list_expiring(Duration::from_secs(300))
            .await?
            .iter()
            .any(|credential| credential.provider_id == provider_id),
        "temporary refresh failure remains eligible for background retry"
    );
    assert!(
        oauth
            .try_begin_refresh(provider_id, original.status_version)
            .await?
            .is_none(),
        "retry must use the current credential version"
    );
    let retry = oauth
        .try_begin_refresh(provider_id, failed.status_version)
        .await?
        .expect("failed refresh can acquire a new lease");
    assert!(
        !oauth
            .fail_refresh(provider_id, lease.status_version, "stale failure")
            .await?
    );
    assert!(
        !oauth
            .cancel_refresh(provider_id, lease.status_version)
            .await?
    );
    assert!(
        oauth
            .complete_refresh(
                provider_id,
                lease.status_version,
                input("stale-access", "stale-refresh"),
            )
            .await
            .is_err(),
        "an obsolete lease cannot replace the retry's credentials"
    );
    let refreshed = oauth
        .complete_refresh(
            provider_id,
            retry.status_version,
            input("new-access", "new-refresh"),
        )
        .await?;
    assert_eq!(refreshed.status, "connected");
    assert_eq!(refreshed.connection_id, original.connection_id);
    assert_eq!(refreshed.access_token, "new-access");
    assert_eq!(refreshed.refresh_token.as_deref(), Some("new-refresh"));
    assert_eq!(refreshed.last_error, None);
    assert!(refreshed.last_refresh_at.is_some());
    let stored = oauth.get(provider_id).await?.expect("refreshed credential");
    assert_eq!(stored.access_token, refreshed.access_token);
    assert_eq!(stored.refresh_token, refreshed.refresh_token);
    assert_eq!(stored.status_version, refreshed.status_version);
    Ok(())
}

#[cfg(test)]
pub(crate) async fn verify_allowance_storage_contract(
    store: &dyn ProviderStore,
    oauth: &dyn OAuthCredentialStore,
    provider: Provider,
) -> anyhow::Result<()> {
    use crate::db::models::AllowanceSuspensionState;
    let id = &provider.id;
    let keys = vec!["daily".to_owned(), "weekly".to_owned()];
    let duplicate_keys = vec!["weekly".to_owned(), "daily".to_owned(), "weekly".to_owned()];
    store
        .replace_guarded_allowance_keys(id, &duplicate_keys)
        .await?;
    assert_eq!(store.guarded_allowance_keys(id).await?, keys);
    let grouped = store
        .list_guarded_allowance_keys(&[id.to_owned(), "missing".into()])
        .await?;
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[id], keys);
    let mut state = AllowanceSuspensionState {
        suspended: true,
        suspended_at: Some("2026-10-02T00:00:00Z".into()),
        triggered_keys: keys.clone(),
        earliest_reset_at: Some(1000),
        evidence_completed_at: 100,
    };
    let mut version = ProviderCredentialVersion {
        provider_revision: provider.revision,
        oauth_status_version: None,
    };
    assert!(
        store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    assert!(store.allowance_suspended_provider_ids().await?.contains(id));
    let unchanged = store.get(id).await?.unwrap();
    assert_eq!(unchanged.revision, provider.revision);
    assert_eq!(unchanged.credential_status, provider.credential_status);
    assert_eq!(
        unchanged.credential_invalid_at,
        provider.credential_invalid_at
    );
    assert_eq!(unchanged.is_enabled, provider.is_enabled);
    state.evidence_completed_at = 99;
    state.suspended = false;
    assert!(
        !store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    state.evidence_completed_at = 100;
    assert!(
        !store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    state.evidence_completed_at = 101;
    state.suspended = true;
    state.suspended_at = Some("2026-10-02T01:00:00Z".into());
    assert!(
        store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    assert_eq!(
        store
            .allowance_suspension(id)
            .await?
            .unwrap()
            .suspended_at
            .as_deref(),
        Some("2026-10-02T00:00:00Z")
    );
    version.provider_revision += 1;
    state.evidence_completed_at = 102;
    assert!(
        !store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    version.provider_revision -= 1;
    oauth
        .upsert(
            id,
            UpsertOAuthCredential {
                driver_key: "driver".into(),
                scheme: "authorization_code".into(),
                access_token: "token".into(),
                refresh_token: None,
                expires_at: None,
                resource_url: None,
                subject_id: None,
                scopes: None,
                meta: None,
            },
        )
        .await?;
    assert!(
        !store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    let oauth_version = oauth.get(id).await?.unwrap().status_version;
    version.oauth_status_version = Some(oauth_version + 1);
    assert!(
        !store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    version.oauth_status_version = Some(oauth_version);
    assert!(
        store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    assert!(store.mark_credential_invalid(id, version).await?);
    version.provider_revision = store.get(id).await?.unwrap().revision;
    let remaining = vec!["weekly".to_owned()];
    store.replace_guarded_allowance_keys(id, &remaining).await?;
    let saved = store.allowance_suspension(id).await?.unwrap();
    assert!(saved.suspended);
    assert_eq!(saved.triggered_keys, remaining);
    assert_eq!(saved.suspended_at.as_deref(), Some("2026-10-02T00:00:00Z"));
    assert_eq!(saved.earliest_reset_at, None);
    state.evidence_completed_at = 103;
    assert!(
        !store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    store.replace_guarded_allowance_keys(id, &[]).await?;
    let saved = store.allowance_suspension(id).await?.unwrap();
    assert!(!saved.suspended);
    assert_eq!(saved.suspended_at, None);
    assert_eq!(saved.earliest_reset_at, None);
    assert!(saved.triggered_keys.is_empty());
    assert!(store.get(id).await?.unwrap().credential_invalid());
    assert!(!store.allowance_suspended_provider_ids().await?.contains(id));
    store.replace_guarded_allowance_keys(id, &keys).await?;
    assert!(
        store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    state.evidence_completed_at = 104;
    state.suspended = false;
    state.suspended_at = None;
    state.triggered_keys.clear();
    state.earliest_reset_at = None;
    assert!(
        store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    assert!(!store.allowance_suspended_provider_ids().await?.contains(id));
    assert!(store.get(id).await?.unwrap().credential_invalid());
    state.evidence_completed_at = 105;
    state.suspended = true;
    state.suspended_at = Some("2026-10-02T02:00:00Z".into());
    state.triggered_keys = keys.clone();
    assert!(
        store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    assert_eq!(
        store.allowance_suspension(id).await?.unwrap().suspended_at,
        state.suspended_at
    );
    store.delete(id).await?;
    assert!(store.guarded_allowance_keys(id).await?.is_empty());
    assert!(store.allowance_suspension(id).await?.is_none());
    assert!(!store.allowance_suspended_provider_ids().await?.contains(id));
    assert!(
        !store
            .write_allowance_suspension(id, version, &state, &keys)
            .await?
    );
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WebAccessApiKeyPermissions {
    pub api_key_enabled: bool,
}

#[derive(Debug, Clone)]
pub struct WebAccessRuntimeConfig {
    pub settings: WebAccessSettings,
    pub web_providers: Vec<WebProvider>,
    pub api_key_permissions: WebAccessApiKeyPermissions,
}

#[derive(Debug, thiserror::Error)]
pub enum WebProviderConflict {
    #[error("WEB_PROVIDER_NAME_CONFLICT")]
    Name,
    #[error("WEB_PROVIDER_SINGLETON_CONFLICT")]
    Singleton,
}

#[async_trait]
pub trait WebProviderStore: Send + Sync {
    async fn list(&self) -> anyhow::Result<Vec<WebProvider>>;
    async fn get(&self, id: &str) -> anyhow::Result<Option<WebProvider>>;
    async fn create(&self, input: CreateWebProvider) -> anyhow::Result<WebProvider> {
        self.create_with_policy(input, false).await
    }
    async fn create_with_policy(
        &self,
        input: CreateWebProvider,
        singleton: bool,
    ) -> anyhow::Result<WebProvider>;
    async fn update(&self, id: &str, input: UpdateWebProvider) -> anyhow::Result<WebProvider>;
    async fn delete(&self, id: &str) -> anyhow::Result<()>;
    async fn record_test_result(
        &self,
        provider_id: &str,
        result: ProviderTestResult,
    ) -> anyhow::Result<()>;
    async fn load_settings(&self) -> anyhow::Result<WebAccessSettings>;
    /// Loads Web Access settings, providers, API-key authorization, and Codex
    /// dependencies together from one consistent database snapshot.
    async fn load_runtime_config(&self, api_key_id: &str)
    -> anyhow::Result<WebAccessRuntimeConfig>;
    async fn save_settings(&self, settings: &WebAccessSettings) -> anyhow::Result<()>;
}

pub(crate) fn validate_web_access_provider_lists(
    providers: &[WebProvider],
    settings: &WebAccessSettings,
) -> anyhow::Result<()> {
    let known: HashSet<_> = providers
        .iter()
        .map(|provider| provider.id.as_str())
        .collect();
    for id in settings
        .search_provider_ids
        .iter()
        .chain(&settings.fetch_provider_ids)
    {
        if !known.contains(id.as_str()) {
            anyhow::bail!("Web Provider not found: {id}");
        }
    }
    Ok(())
}

/// COMMIT 已发起；不能把缺失的响应当成回滚。
#[derive(Debug, thiserror::Error)]
#[error("binding commit outcome unknown")]
pub struct BindingCommitUnknown;

/// 复制只追加新目标，不能用校验时读取的旧快照替换其他实例刚写入的目标。
#[derive(Default)]
pub struct BindingChanges {
    pub model_changes: Vec<ModelChangeRecord>,
    pub models: Vec<NewProviderModelRecord>,
    pub connection: Option<(Provider, Option<UpsertOAuthCredential>)>,
    pub append_to: Option<String>,
    pub publication: Option<crate::plugin::VendorPublicationFence>,
}

pub(super) fn append_targets(
    route: &mut PutRoute,
    current: &RouteConfig,
    destination: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        route.id.as_ref() == Some(&current.id) && route.purpose == current.purpose,
        "Route changed during copy"
    );
    let targets = route
        .targets
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("missing copied targets"))?;
    let mut additions = Vec::new();
    for target in targets.drain(..) {
        let dest = target.resolve_destination()?;
        if !current
            .targets
            .iter()
            .any(|saved| saved.destination == dest)
        {
            anyhow::ensure!(
                target.provider_id == destination,
                "Route changed during copy"
            );
            additions.push(target);
        }
    }
    targets.extend(current.targets.iter().map(|saved| {
        let mut target = crate::db::models::CreateTarget::from_target_config(saved);
        if current.purpose != Some(crate::db::models::RoutePurpose::Inference) {
            target.thinking_level_map.clear();
        }
        target
    }));
    targets.extend(additions);
    route.display_name.clone_from(&current.display_name);
    route.selection_strategy.clone_from(&current.balance);
    route.is_enabled = current.is_enabled;
    route.default_thinking_level = current
        .default_thinking_level
        .as_deref()
        .and_then(|value| stravia_runtime_contract::thinking::ThinkingLevel::from_wire(value).ok());
    route.billing = None;
    Ok(())
}

#[async_trait]
pub trait RouteStore: Send + Sync {
    async fn list(&self) -> anyhow::Result<Vec<RouteConfig>>;
    async fn list_active(&self) -> anyhow::Result<Vec<RouteConfig>>;
    async fn get(&self, route_id: &str) -> anyhow::Result<Option<RouteConfig>>;
    /// 按内部 `models.id` 读取首次绑定时冻结的空间；从未绑定文本模型或路由已删除时返回 None。
    async fn text_space_id(&self, route_key: &str) -> anyhow::Result<Option<String>>;
    /// `targets: None` 不重写目标；`Some` 原子替换目标集并保留相同目的地的 ID。
    /// 文本路由在保存事务中核验完整目标集（含禁用目标），不允许覆盖已冻结的空间。
    /// 原用途、目标不变的停用操作不要求修复已漂移的副本，重新启用时仍须校验。
    async fn put(&self, route: PutRoute) -> anyhow::Result<RouteConfig>;
    /// 在同一事务内新增所需清单项并按顺序写入路由。目标替换语义与 put 相同，冲突时全部回滚。
    async fn put_batch(&self, routes: Vec<PutRoute>, changes: BindingChanges)
    -> anyhow::Result<()>;
    async fn delete(&self, route_id: &str) -> anyhow::Result<()>;
}

#[async_trait]
pub trait ProviderModelStore: Send + Sync {
    async fn list_for_provider(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Vec<ProviderModelRecord>>;
    /// 路由投影只读规格，不加载价格规则。持久化后端批量选取精确命中行，
    /// 仅未命中的 Provider 需要完整清单供 ModelIndex 判断别名唯一性。
    async fn route_model_specs(
        &self,
        targets: &HashSet<(String, String)>,
    ) -> anyhow::Result<HashMap<(String, String), ProviderModelRecord>> {
        let mut records = Vec::new();
        for provider in targets
            .iter()
            .map(|(provider, _)| provider)
            .collect::<HashSet<_>>()
        {
            records.extend(self.list_for_provider(provider).await?);
        }
        crate::provider_models::ModelIndex::project_rows(
            targets,
            records,
            |row| (&row.provider_id, &row.model_id),
            Ok,
        )
    }

    /// 每个 Provider 的 Provider Model 总数、可用数与可用模型声明的路由用途；没有清单的 Provider 不在结果中。
    /// 可用性与用途判定分别与 [`ProviderModelRecord::effective_available`] 和
    /// [`crate::provider_models::ProviderModelMetadata::supports_route_purpose`] 同源。
    async fn count_by_provider(&self) -> anyhow::Result<HashMap<String, ProviderModelCounts>>;
    /// Batch exact IDs of effectively available models, using the same availability
    /// rule as `ProviderModelRecord::effective_available`. Missing Providers are omitted;
    /// storage and decoding errors propagate.
    async fn available_model_ids_by_provider(
        &self,
    ) -> anyhow::Result<HashMap<String, HashSet<String>>>;
    async fn get(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> anyhow::Result<Option<ProviderModelRecord>>;
    /// 优先精确 model_id；别名必须唯一，两个带命名空间的 ID 只允许大小写差异。
    ///
    /// `/v1/models` 同步的清单 ID 可能带命名空间前缀或大小写差异
    /// （`zhipuai/glm-4.6` vs `glm-4.6`、`GLM-4.6`），而路由 Target 的 model
    /// 保留用户输入。限定名先按完整名称忽略大小写匹配，再尝试全局唯一的短名。
    async fn find(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> anyhow::Result<Option<ProviderModelRecord>> {
        if let Some(record) = self.get(provider_id, model_id.trim()).await? {
            return Ok(Some(record));
        }
        let needle = model_id_match_key(model_id);
        if model_id.trim().is_empty() {
            return Ok(None);
        }
        let records = self.list_for_provider(provider_id).await?;
        if model_id.contains('/') {
            let mut qualified = records
                .iter()
                .enumerate()
                .filter(|(_, row)| row.model_id.eq_ignore_ascii_case(model_id.trim()));
            if let Some((index, _)) = qualified.next() {
                if qualified.next().is_some() {
                    return Ok(None);
                }
                return Ok(records.into_iter().nth(index));
            }
        }
        if needle.is_empty() {
            return Ok(None);
        }
        let mut matches = records
            .into_iter()
            .filter(|record| model_id_match_key(&record.model_id) == needle);
        let matched = matches.next();
        if matches.next().is_some() {
            return Ok(None);
        }
        Ok(matched
            .filter(|row| crate::provider_models::model_alias_allowed(model_id, &row.model_id)))
    }
    async fn apply_reconciliation(
        &self,
        provider_id: &str,
        reconciliation: ProviderModelReconciliation,
        validate_map: &ProviderModelThinkingMapValidator<'_>,
    ) -> anyhow::Result<()>;
    async fn create(
        &self,
        input: NewProviderModelRecord,
        change_record: Option<ModelChangeRecord>,
    ) -> anyhow::Result<ProviderModelMutation>;
    async fn update_metadata(
        &self,
        provider_id: &str,
        model_id: &str,
        metadata: crate::provider_models::ProviderModelMetadata,
        snapshot_state: crate::provider_models::SnapshotState,
        expected_revision: i64,
    ) -> anyhow::Result<ProviderModelMutation>;
    /// 原子写回来源字段、取消固定、最新 Target 的 Generated Mapping 与配置变更通知。
    /// 返回同一事务内准备好的完整运行时快照，提交后不再执行可失败的读取。
    /// `validate_map` 使用新规格校验每个关联 Target，包括未变化的手工映射。
    /// `before_commit` 在最终提交前复检 Vendor 许可；失败则全部回滚。
    async fn restore(
        &self,
        provider_id: &str,
        model_id: &str,
        input: RestoreProviderModel,
        validate_map: &ProviderModelThinkingMapValidator<'_>,
        before_commit: &(dyn Fn() -> anyhow::Result<()> + Send + Sync),
    ) -> anyhow::Result<ProviderModelRestore>;
    async fn update_selection_policy(
        &self,
        provider_id: &str,
        model_id: &str,
        policy: ProviderModelSelectionPolicy,
        expected_revision: i64,
        change_record: Option<ModelChangeRecord>,
    ) -> anyhow::Result<ProviderModelMutation>;
    async fn sync_state(&self, provider_id: &str) -> anyhow::Result<ProviderModelSyncState>;
    async fn list_sync_states(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<HashMap<String, ProviderModelSyncState>> {
        let mut states = HashMap::with_capacity(provider_ids.len());
        for id in provider_ids {
            states.insert(id.clone(), self.sync_state(id).await?);
        }
        Ok(states)
    }
    async fn set_automatic_sync(
        &self,
        provider_id: &str,
        enabled: bool,
    ) -> anyhow::Result<ProviderModelSyncState>;
    async fn save_sync_failure(
        &self,
        provider_id: &str,
        summary: ProviderModelSyncSummary,
        record: ModelChangeRecord,
    ) -> anyhow::Result<()>;
    async fn list_changes(&self, query: ModelChangeQuery) -> anyhow::Result<ModelChangePage>;
    async fn get_change(&self, id: &str) -> anyhow::Result<Option<ModelChangeRecord>>;
    async fn prune_changes(&self, before: &str) -> anyhow::Result<()>;
    async fn delete_manual(&self, provider_id: &str, model_id: &str) -> anyhow::Result<bool>;
}

pub use stravia_runtime_contract::SettingsStore;
pub use stravia_worker::store::{WorkerStorage, WorkerStore};

/// Durable cumulative spend for one API Key. A missing row is zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct ApiKeySpend {
    pub spent_custom_nanos: i64,
    pub spent_usd_unconverted_nanos: i64,
    /// 最近一次生效的手动或自动清零时刻，RFC 3339 UTC。
    pub reset_at: Option<String>,
    /// 清零计划与累计金额在同一行更新，避免并发配置写入覆盖入账。
    pub reset_policy: Option<sqlx::types::Json<crate::spend_reset::SpendResetPolicy>>,
    /// 下次清零的 Unix 秒；无计划时为 None。
    pub next_reset_at: Option<i64>,
}

/// Durable cumulative spend for one Project. A missing row is zero.
pub type ProjectSpend = ApiKeySpend;

/// 跨项目的个人消费投影。未配置时不限额，但仍累计实际消费。
#[derive(Clone, Debug, Default, sqlx::FromRow)]
pub struct UserSpend {
    pub spend_limit_nanos: Option<i64>,
    #[sqlx(flatten)]
    pub spend: ApiKeySpend,
}

/// 用户消费写入只调整金额、计划或清零本层，不操作密钥、项目和请求频率。
pub enum UserSpendChange {
    Update(crate::db::models::UpdateUserSpend),
    Reset,
}

/// One append-only Provider cost-plan effective record.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderCostPlan {
    pub id: String,
    pub provider_id: String,
    /// UTC epoch milliseconds; equals the write time.
    pub effective_from: i64,
    pub basis: CostBasis,
    pub period: Option<SubscriptionPeriod>,
    /// Frozen dual amount; `None` for usage-based plans.
    pub price: Option<Amount>,
    pub price_currency: Option<CurrencyKind>,
    pub created_at: String,
}

/// Admin input before freezing the dual amount and write timestamp.
#[derive(Debug, Clone)]
pub struct NewProviderCostPlan {
    pub basis: CostBasis,
    pub period: Option<SubscriptionPeriod>,
    pub price: Option<Decimal>,
    pub currency: Option<CurrencyKind>,
}

#[async_trait]
pub trait MoneyStore: Send + Sync {
    async fn custom_currency(&self) -> anyhow::Result<Option<CustomCurrency>>;
    /// First setup converts every non-null spend limit by `first_rate` in the
    /// same transaction; later saves keep `first_rate`/`configured_at`.
    async fn save_custom_currency(
        &self,
        symbol: &str,
        usd_rate: Decimal,
        expected: Option<&CustomCurrency>,
    ) -> anyhow::Result<CustomCurrency>;
    async fn provider_cost_plans(&self, provider_id: &str)
    -> anyhow::Result<Vec<ProviderCostPlan>>;
    /// Includes plans whose Provider was deleted, ordered by provider then time.
    async fn all_provider_cost_plans(&self) -> anyhow::Result<Vec<ProviderCostPlan>>;
    async fn append_provider_cost_plan(
        &self,
        provider_id: &str,
        input: NewProviderCostPlan,
    ) -> anyhow::Result<ProviderCostPlan>;
    async fn current_provider_cost_plan(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Option<ProviderCostPlan>> {
        Ok(super::money::current_provider_cost_plan(
            self.provider_cost_plans(provider_id).await?,
        ))
    }
    /// The plan in effect per Provider, selected with the same rule as
    /// [`MoneyStore::current_provider_cost_plan`].
    async fn current_provider_cost_plans(
        &self,
    ) -> anyhow::Result<HashMap<String, ProviderCostPlan>> {
        Ok(super::money::current_provider_cost_plans(
            self.all_provider_cost_plans().await?,
        ))
    }
    /// A missing row returns zero, never an error.
    async fn api_key_spend(&self, api_key_id: &str) -> anyhow::Result<ApiKeySpend>;
    /// 读取稳定用户 ID 的有效周期，缺行按不限额和零消费返回；存储或计划错误向上传播。
    async fn user_spend(&self, user_id: &str) -> anyhow::Result<UserSpend>;
    /// 串行化同一用户的入账与配置，返回提交时的状态；校验或写入失败时回滚。
    async fn change_user_spend(
        &self,
        user_id: &str,
        change: UserSpendChange,
        expected: &UserSpend,
    ) -> anyhow::Result<UserSpend>;
    /// Resets the cumulative columns only; details and stats stay untouched.
    async fn reset_api_key_spend(&self, api_key_id: &str) -> anyhow::Result<ApiKeySpend>;
    /// A missing row returns zero, never an error.
    async fn project_spend(&self, project_id: &str) -> anyhow::Result<ProjectSpend>;
    /// Resets the cumulative columns only; details, stats, and API key spend stay untouched.
    async fn reset_project_spend(&self, project_id: &str) -> anyhow::Result<ProjectSpend>;
}

struct UnsupportedMoneyStore;

static UNSUPPORTED_MONEY: UnsupportedMoneyStore = UnsupportedMoneyStore;

#[async_trait]
impl MoneyStore for UnsupportedMoneyStore {
    async fn custom_currency(&self) -> anyhow::Result<Option<CustomCurrency>> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }

    async fn save_custom_currency(
        &self,
        _symbol: &str,
        _usd_rate: Decimal,
        _expected: Option<&CustomCurrency>,
    ) -> anyhow::Result<CustomCurrency> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }

    async fn provider_cost_plans(
        &self,
        _provider_id: &str,
    ) -> anyhow::Result<Vec<ProviderCostPlan>> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }

    async fn all_provider_cost_plans(&self) -> anyhow::Result<Vec<ProviderCostPlan>> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }

    async fn append_provider_cost_plan(
        &self,
        _provider_id: &str,
        _input: NewProviderCostPlan,
    ) -> anyhow::Result<ProviderCostPlan> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }

    async fn user_spend(&self, _user_id: &str) -> anyhow::Result<UserSpend> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }

    async fn change_user_spend(
        &self,
        _user_id: &str,
        _change: UserSpendChange,
        _expected: &UserSpend,
    ) -> anyhow::Result<UserSpend> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }

    async fn api_key_spend(&self, _api_key_id: &str) -> anyhow::Result<ApiKeySpend> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }

    async fn reset_api_key_spend(&self, _api_key_id: &str) -> anyhow::Result<ApiKeySpend> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }

    async fn project_spend(&self, _project_id: &str) -> anyhow::Result<ProjectSpend> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }

    async fn reset_project_spend(&self, _project_id: &str) -> anyhow::Result<ProjectSpend> {
        anyhow::bail!("selected storage backend does not support money configuration")
    }
}

#[async_trait]
pub trait ProjectStore: Send + Sync {
    async fn list(&self) -> anyhow::Result<Vec<ProjectWithBindings>>;
    async fn get(&self, id: &str) -> anyhow::Result<Option<ProjectWithBindings>>;
    async fn get_default(&self) -> anyhow::Result<Option<ProjectWithBindings>>;
    async fn create(&self, input: CreateProject) -> anyhow::Result<ProjectWithBindings>;
    async fn update(&self, id: &str, input: UpdateProject) -> anyhow::Result<ProjectWithBindings>;
    async fn update_feature_overrides(
        &self,
        id: &str,
        feature_overrides: serde_json::Value,
    ) -> anyhow::Result<ProjectWithBindings>;
    async fn delete(&self, id: &str) -> anyhow::Result<()>;
    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool>;
    async fn list_api_key_ids_and_names(
        &self,
        project_id: &str,
    ) -> anyhow::Result<Vec<(String, String)>>;
}

#[async_trait]
pub trait ApiKeyStore: Send + Sync {
    /// 读取稳定管理用户 ID 的跨项目入口上限；未配置返回 None，存储错误向上传播。
    async fn user_rpm_limit(&self, user_id: &str) -> anyhow::Result<Option<i32>>;
    /// 设置已授权用户的正整数入口上限，None 恢复不限；失败不发布新配置。
    async fn set_user_rpm_limit(
        &self,
        user_id: &str,
        limit: Option<i32>,
        expected: Option<i32>,
    ) -> anyhow::Result<()>;
    /// Return matching keys and their pre-pagination count. An absent limit lists every match.
    async fn query_keys(
        &self,
        project_id: Option<&str>,
        search: &str,
        limit: Option<u32>,
        offset: u32,
    ) -> anyhow::Result<(Vec<ApiKeyWithBindings>, i64)>;
    /// List all keys across projects for global consumers.
    async fn list(&self) -> anyhow::Result<Vec<ApiKeyWithBindings>> {
        Ok(self.query_keys(None, "", None, 0).await?.0)
    }
    async fn get(&self, id: &str) -> anyhow::Result<Option<ApiKeyWithBindings>>;
    /// 持久化已授权的密钥；所有者由管理身份提供，显式共享时为 `None`。写入失败时返回存储错误。
    async fn create(
        &self,
        owner_user_id: Option<&str>,
        input: CreateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings>;
    async fn update(&self, id: &str, input: UpdateApiKey) -> anyhow::Result<ApiKeyWithBindings>;
    async fn delete(&self, id: &str) -> anyhow::Result<()>;
    /// Case-insensitive collision in the target project, excluding the edited key.
    async fn exists_by_name(
        &self,
        project_id: &str,
        name: &str,
        exclude_id: Option<&str>,
    ) -> anyhow::Result<bool>;
    async fn exists_by_key(&self, key: &str, exclude_id: Option<&str>) -> anyhow::Result<bool>;
}

#[async_trait]
pub trait AuthAccessStore: Send + Sync {
    async fn find_api_key(&self, raw_key: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>>;
    async fn find_api_key_by_id(&self, id: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>>;
    async fn find_project_by_id(&self, _id: &str) -> anyhow::Result<Option<ProjectAccessRecord>> {
        Ok(None)
    }
    /// 返回 CLI 当前项目显式授权的路由 ID；不支持项目授权的宿主默认拒绝。
    async fn project_model_ids(&self, _project_id: &str) -> anyhow::Result<Vec<String>> {
        anyhow::bail!("project route authorization is unavailable")
    }
    /// Returns whether the API key is authorized to access `model_id` (either
    /// via `allow_all_models` or an explicit `api_key_models` binding).
    async fn model_access_allowed(&self, api_key_id: &str, model_id: &str) -> anyhow::Result<bool>;
    /// Returns the model IDs explicitly bound to the API key.
    async fn list_bound_model_ids(&self, api_key_id: &str) -> anyhow::Result<Vec<String>>;
}

#[derive(Debug, Clone, Default)]
pub struct RouteSchedulingUsage {
    pub targets: Vec<crate::router::TargetSchedulingSnapshot>,
    pub stale: bool,
}

#[async_trait]
pub trait UsageStatsStore: Send + Sync {
    async fn route_scheduling_snapshot(&self) -> RouteSchedulingUsage;
    /// 全局口径读取 `scope='global'`；过滤口径读取所选 `provider` / `api_key`
    /// 边际桶并限定 `identity`。`api_key` 口径包含完整请求级与上游指标，
    /// `provider` 口径仅包含上游尝试指标。
    async fn stats_overview(
        &self,
        window: StatsWindow,
        filter: StatsFilter,
    ) -> anyhow::Result<StatsOverview>;
    /// Coarsen UTC base buckets over the complete selected interval to at most
    /// 512 presentation buckets, aligned to its start when explicitly selected.
    async fn stats_series(
        &self,
        window: StatsWindow,
        filter: StatsFilter,
        bucket_ms: i64,
    ) -> anyhow::Result<Vec<StatsSeries>>;
    async fn stats_by_model(
        &self,
        window: StatsWindow,
        filter: StatsFilter,
    ) -> anyhow::Result<Vec<ModelStats>>;
    async fn stats_upstream_models(
        &self,
        window: StatsWindow,
        filter: StatsFilter,
    ) -> anyhow::Result<Vec<UpstreamModelBreakdownRow>>;
    async fn stats_by_provider(&self, window: StatsWindow) -> anyhow::Result<Vec<ProviderStats>>;
    async fn stats_by_worker(&self, window: StatsWindow) -> anyhow::Result<Vec<WorkerStats>>;
    /// Group key usage by immutable key ID after restricting to the request-time project, if provided.
    async fn stats_by_api_key(
        &self,
        window: StatsWindow,
        project_id: Option<&str>,
    ) -> anyhow::Result<Vec<ApiKeyStats>>;
    async fn stats_by_source(
        &self,
        window: crate::db::models::StatsWindow,
        project_id: Option<&str>,
    ) -> anyhow::Result<Vec<crate::db::models::UsageSourceStats>>;
    async fn stats_by_project(&self, window: StatsWindow) -> anyhow::Result<Vec<ProjectStats>>;
}

#[async_trait]
pub trait OAuthCredentialStore: Send + Sync {
    async fn get(&self, provider_id: &str) -> anyhow::Result<Option<OAuthCredential>>;
    async fn list_for_providers(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<HashMap<String, OAuthCredential>> {
        let mut creds = HashMap::with_capacity(provider_ids.len());
        for id in provider_ids {
            if let Some(cred) = self.get(id).await? {
                creds.insert(id.clone(), cred);
            }
        }
        Ok(creds)
    }
    async fn upsert(
        &self,
        provider_id: &str,
        input: UpsertOAuthCredential,
    ) -> anyhow::Result<OAuthCredential>;
    async fn delete(&self, provider_id: &str) -> anyhow::Result<()>;
    async fn try_begin_refresh(
        &self,
        provider_id: &str,
        expected_version: i32,
    ) -> anyhow::Result<Option<OAuthCredential>>;
    async fn cancel_refresh(
        &self,
        provider_id: &str,
        expected_version: i32,
    ) -> anyhow::Result<bool>;
    async fn complete_refresh(
        &self,
        provider_id: &str,
        expected_version: i32,
        input: UpsertOAuthCredential,
    ) -> anyhow::Result<OAuthCredential>;
    async fn fail_refresh(
        &self,
        provider_id: &str,
        expected_version: i32,
        error_message: &str,
    ) -> anyhow::Result<bool>;
    async fn list_expiring(&self, before: Duration) -> anyhow::Result<Vec<OAuthCredential>>;
    async fn recover_stale_refreshing(&self, timeout: Duration) -> anyhow::Result<u64>;
}

#[derive(Clone)]
pub struct AdminIdentityRecord {
    pub username: Option<String>,
    pub password_hash: Option<String>,
    pub jwt_secret: String,
    pub credential_revision: i64,
}

#[derive(Clone)]
pub struct AdminSessionRecord {
    pub id: String,
    pub credential_revision: i64,
    pub refresh_hash: String,
    pub expires_at: i64,
    pub revoked: bool,
}

pub struct NewAdminIdentity<'a> {
    pub username: Option<&'a str>,
    pub password_hash: Option<&'a str>,
    pub jwt_secret: &'a str,
}

pub struct NewAdminSession<'a> {
    pub id: &'a str,
    pub credential_revision: i64,
    pub refresh_hash: &'a str,
    pub expires_at: i64,
}

#[async_trait]
pub trait AdminIdentityStore: Send + Sync {
    async fn load_identity(&self) -> anyhow::Result<Option<AdminIdentityRecord>>;
    async fn create_identity(&self, identity: NewAdminIdentity<'_>) -> anyhow::Result<bool>;
    async fn create_session(&self, session: NewAdminSession<'_>) -> anyhow::Result<bool>;
    async fn load_session_by_id(&self, id: &str) -> anyhow::Result<Option<AdminSessionRecord>>;
    async fn load_session_by_refresh_hash(
        &self,
        refresh_hash: &str,
    ) -> anyhow::Result<Option<AdminSessionRecord>>;
    async fn rotate_refresh(
        &self,
        id: &str,
        expected_refresh_hash: &str,
        new_refresh_hash: &str,
    ) -> anyhow::Result<bool>;
    async fn revoke_session(&self, id: &str) -> anyhow::Result<()>;
    async fn update_username(&self, expected_revision: i64, username: &str)
    -> anyhow::Result<bool>;
    /// Updates credentials atomically and revokes all active sessions.
    ///
    /// When `username` is `None`, preserves the current database username (including any
    /// concurrent username-only update) and returns the committed username if the revision matched.
    async fn update_credentials_and_revoke_all(
        &self,
        expected_revision: i64,
        username: Option<&str>,
        password_hash: &str,
    ) -> anyhow::Result<Option<Option<String>>>;
    async fn recover_credentials_and_revoke_all(
        &self,
        username: &str,
        password_hash: &str,
    ) -> anyhow::Result<bool>;
}

#[async_trait]
pub trait StorageBootstrap: Send + Sync {
    /// 注入存储时沿用原后端。内存实现没有持久池；装饰器应转发 bootstrap。
    fn persistence_backend(&self) -> anyhow::Result<Option<super::PersistenceBackend>> {
        Ok(None)
    }

    async fn health(&self) -> anyhow::Result<StorageHealth>;
}

/// An immutable admission of a client prompt, independent of a delivered generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAdmission {
    pub id: String,
    pub principal: String,
    pub parent_id: Option<String>,
    pub atomic_lineage_created: bool,
    pub ordinal: i64,
    pub user_turn_index: Option<i64>,
    pub dialogue_prompt_index: Option<i64>,
    pub context_window_id: Option<uuid::Uuid>,
    pub context_window_index: Option<u64>,
    pub created_at_ms: i64,
    pub conversation_id: String,
    pub conversation_created_at_ms: i64,
    pub user_prompt_id: Option<String>,
    pub user_prompt_created_at_ms: Option<i64>,
    pub logical_turn_id: String,
    pub logical_turn_created_at_ms: i64,
    pub history_count: i64,
    pub prefix_digest: String,
    pub controls_digest: String,
}

/// 父准入已被清理。由插入准入的同一事务确认，事务随之整体回滚，调用方可以换一个父节点重来。
#[derive(Debug, thiserror::Error)]
#[error("admission parent not found")]
pub(crate) struct AdmissionParentMissing;

#[async_trait]
pub trait PromptAdmissionStore: Send + Sync {
    fn memory_history_lock(&self) -> Option<Arc<tokio::sync::RwLock<()>>> {
        None
    }
    /// True when backed by the same SQLite/PostgreSQL database as `PluginStore`,
    /// allowing admission insertion to share the atomic-lineage fork transaction.
    fn shares_sql_database(&self) -> bool {
        false
    }
    async fn history_epoch(&self) -> anyhow::Result<i64>;
    async fn insert_at_epoch(
        &self,
        admission: &PromptAdmission,
        expected_epoch: i64,
    ) -> anyhow::Result<()>;
    async fn insert(&self, admission: &PromptAdmission) -> anyhow::Result<()> {
        let epoch = self.history_epoch().await?;
        self.insert_at_epoch(admission, epoch).await
    }
    async fn get(&self, principal: &str, id: &str) -> anyhow::Result<Option<PromptAdmission>>;
    /// Returns all matches, without truncation or deduplication of admissions.
    async fn find_prefixes(
        &self,
        principal: &str,
        controls_digest: &str,
        prefixes: &[(i64, String)],
    ) -> anyhow::Result<Vec<PromptAdmission>>;
    /// Removes expired admissions except ancestors of live admissions.
    async fn prune_before(&self, cutoff_ms: i64) -> anyhow::Result<u64>;
    async fn purge_principal(&self, principal: &str) -> anyhow::Result<u64>;
    async fn clear(&self) -> anyhow::Result<u64>;
    /// 仅供内存原子状态与准入联合清理使用；调用方已持有同一把历史写锁，不能重入。
    async fn clear_memory_locked(
        &self,
        _history: &tokio::sync::RwLockWriteGuard<'_, ()>,
    ) -> anyhow::Result<u64> {
        anyhow::bail!("memory admission history lock unavailable")
    }
}

#[async_trait]
pub trait AudioTranscriptDerivativeStore: Send + Sync {
    async fn find_derivative(
        &self,
        principal: &str,
        source_artifact_id: &str,
        stt_route_id: &str,
        params_hash: &str,
    ) -> anyhow::Result<Option<stravia_worker::AudioTranscriptDerivativeRecord>>;
    async fn find_latest_for_source(
        &self,
        principal: &str,
        source_artifact_id: &str,
    ) -> anyhow::Result<Option<stravia_worker::AudioTranscriptDerivativeRecord>>;
    async fn insert_ignore(
        &self,
        input: stravia_worker::UpsertAudioTranscriptDerivative,
    ) -> anyhow::Result<bool>;
    async fn delete_by_artifact(&self, artifact_id: &str) -> anyhow::Result<u64>;
    async fn purge_principal(&self, principal: &str) -> anyhow::Result<u64>;
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub async fn verify_worker_storage_contract(
    workers: Arc<dyn WorkerStore>,
    artifact_id_for_download: Option<&str>,
) -> anyhow::Result<()> {
    use crate::error::{ResourceBlocker, ResourceInUseError};
    use stravia_worker::{
        CreateManagedSidecarWorker, CreateWorker, CreateWorkerModelDownloadJob,
        DownloadTransferSource, EngineSpecSourceKind, IssueTransferGrant, ReportedWorkerModel,
        TransitionDownloadJob, UpdateDownloadJobProgress, UpdateWorker,
        UpdateWorkerModelOperations, UpsertWorkerEngineSpecCache, WorkerDeleteGuard,
        WorkerDownloadJobStage, WorkerDownloadJobStatus, WorkerListFilter,
        WorkerModelSelectionPolicy, token_hash_for_raw,
    };
    use stravia_worker_contract::{
        AcceleratorBackend, DeploymentMode, HardwareSnapshot, InstalledEngineRuntimeSnapshot,
        ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind, ModelSourceKind,
        ModelSourceMetadata, NodePolicy, ProtocolVersion, RuntimeSnapshot, StorageSnapshot,
        WorkerAdminState, WorkerEngineId,
    };

    // 1. Managed sidecar singleton idempotency + concurrency.
    let (s1, s2) = tokio::join!(
        workers.get_or_create_managed_sidecar(CreateManagedSidecarWorker::default()),
        workers.get_or_create_managed_sidecar(CreateManagedSidecarWorker::default()),
    );
    let sidecar1 = s1?;
    let sidecar2 = s2?;
    assert_eq!(sidecar1.id, sidecar2.id);
    assert_eq!(sidecar1.deployment_mode, DeploymentMode::ManagedSidecar);
    assert!(
        workers
            .create_worker(CreateWorker {
                deployment_mode: DeploymentMode::ManagedSidecar,
                name: "Duplicate Sidecar".to_owned(),
                notes: String::new(),
                tags: Vec::new(),
                admin_state: WorkerAdminState::Active,
                node_policy: NodePolicy::default(),
                cost_config_json: None,
            })
            .await
            .is_err(),
        "must reject creating a second managed_sidecar worker"
    );

    // 2. Remote worker CRUD, filter & snapshots.
    let remote = workers
        .create_worker(CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: "GPU Worker A".to_owned(),
            notes: "rack-1".to_owned(),
            tags: vec!["gpu".to_owned(), "audio".to_owned()],
            admin_state: WorkerAdminState::Pending,
            node_policy: NodePolicy {
                max_concurrent_tasks: Some(4),
                ..Default::default()
            },
            cost_config_json: Some(serde_json::json!({ "hourly_usd": 1.25 })),
        })
        .await?;
    assert_eq!(remote.admin_state, WorkerAdminState::Pending);
    assert_eq!(remote.tags, vec!["gpu", "audio"]);

    let pending_list = workers
        .list_workers(WorkerListFilter {
            admin_states: Some(vec![WorkerAdminState::Pending]),
            deployment_mode: Some(DeploymentMode::Remote),
        })
        .await?;
    assert_eq!(pending_list.len(), 1);
    assert_eq!(pending_list[0].id, remote.id);

    let updated = workers
        .update_worker(
            &remote.id,
            UpdateWorker {
                name: Some("GPU Worker Alpha".to_owned()),
                notes: Some("rack-2".to_owned()),
                tags: Some(vec!["gpu".to_owned()]),
                ..Default::default()
            },
        )
        .await?
        .expect("worker exists");
    assert_eq!(updated.name, "GPU Worker Alpha");
    assert_eq!(updated.notes, "rack-2");

    // 清除代理与不涉及代理的策略更新无论以何种顺序取得锁，均不能复活旧代理或回滚策略。
    let with_policy = |proxy_override, limit| UpdateWorker {
        node_policy: Some(NodePolicy {
            proxy_override,
            max_concurrent_tasks: Some(limit),
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = stravia_worker_contract::OutboundProxyPolicy::System;
    workers
        .update_worker(&remote.id, with_policy(Some(proxy.clone()), 2))
        .await?
        .unwrap();
    let preserved = workers
        .update_worker(&remote.id, with_policy(None, 3))
        .await?
        .unwrap();
    assert_eq!(preserved.node_policy.proxy_override, Some(proxy));
    let (cleared, changed) = tokio::try_join!(
        workers.update_worker(
            &remote.id,
            UpdateWorker {
                clear_proxy_override: true,
                ..Default::default()
            }
        ),
        workers.update_worker(&remote.id, with_policy(None, 4)),
    )?;
    assert!(cleared.unwrap().node_policy.proxy_override.is_none());
    assert_eq!(changed.unwrap().node_policy.max_concurrent_tasks, Some(4));
    let merged = workers.get_worker(&remote.id).await?.unwrap();
    assert!(merged.node_policy.proxy_override.is_none());
    assert_eq!(merged.node_policy.max_concurrent_tasks, Some(4));

    // 两个扩展分别写自己的策略，同时修改普通节点字段；最后一笔不能覆盖前两笔。
    let (first, second, renamed) = tokio::try_join!(
        workers.set_extension_policy(&remote.id, "example.a.v1", serde_json::json!({"limit": 2})),
        workers.set_extension_policy(&remote.id, "example.b.v1", serde_json::json!([false, 0])),
        workers.update_worker(
            &remote.id,
            UpdateWorker {
                notes: Some("rack-3".into()),
                ..Default::default()
            }
        ),
    )?;
    assert_eq!(
        first.unwrap().node_policy.extension_policies["example.a.v1"]["limit"],
        2
    );
    assert_eq!(
        second.unwrap().node_policy.extension_policies["example.b.v1"],
        serde_json::json!([false, 0])
    );
    assert_eq!(renamed.unwrap().notes, "rack-3");
    let latest = workers.get_worker(&remote.id).await?.unwrap();
    assert_eq!(latest.notes, "rack-3");
    assert_eq!(latest.node_policy.max_concurrent_tasks, Some(4));
    assert_eq!(
        latest.node_policy.extension_policies["example.a.v1"]["limit"],
        2
    );
    assert_eq!(
        latest.node_policy.extension_policies["example.b.v1"],
        serde_json::json!([false, 0])
    );
    let replaced = workers
        .set_extension_policy(
            &remote.id,
            " example.a.v1 ",
            serde_json::json!({"on": false}),
        )
        .await?
        .unwrap();
    assert_eq!(
        replaced.node_policy.extension_policies["example.a.v1"],
        serde_json::json!({"on": false})
    );
    assert_eq!(
        replaced.node_policy.extension_policies["example.b.v1"],
        serde_json::json!([false, 0])
    );
    assert!(
        workers
            .set_extension_policy(&remote.id, " ", serde_json::Value::Null)
            .await
            .is_err()
    );
    assert!(
        workers
            .set_extension_policy("missing", "example.a.v1", serde_json::Value::Null)
            .await?
            .is_none()
    );

    let hw = HardwareSnapshot {
        os: "linux".to_owned(),
        arch: "x86_64".to_owned(),
        hostname: Some("worker-a".to_owned()),
        cpu_model: "EPYC".to_owned(),
        cpu_cores: 16,
        total_memory_bytes: 64 * 1024 * 1024 * 1024,
        available_memory_bytes: 48 * 1024 * 1024 * 1024,
        gpu_devices: Vec::new(),
        storage: StorageSnapshot {
            runtime_root_total_bytes: 500 * 1024 * 1024 * 1024,
            runtime_root_available_bytes: 250 * 1024 * 1024 * 1024,
            state_dir_available_bytes: None,
        },
    };
    let rt = RuntimeSnapshot {
        worker_software_version: "1.0.0".to_owned(),
        protocol_version: ProtocolVersion::CURRENT,
        supported_features: vec!["audio_transcription".to_owned()],
        installed_components: Vec::new(),
        installed_engines: vec![InstalledEngineRuntimeSnapshot {
            engine_id: WorkerEngineId::new("llama.cpp"),
            version: "b5000".to_owned(),
            variant: "cpu".to_owned(),
            abi_version: Some("1".to_owned()),
            source_sha256: None,
            supported_backends: vec![AcceleratorBackend::Cpu],
            disk_bytes: Some(100_000_000),
        }],
    };
    assert!(
        workers
            .update_worker_snapshots(&remote.id, Some(&hw), Some(&rt), Some(1_000_000))
            .await?
    );
    let fetched = workers.get_worker(&remote.id).await?.expect("worker");
    assert_eq!(fetched.hardware_snapshot.as_ref(), Some(&hw));
    assert_eq!(fetched.runtime_snapshot.as_ref(), Some(&rt));
    assert_eq!(fetched.last_seen_at, Some(1_000_000));

    // 3. Enrollment token issuance, revocation, and atomic concurrent replay prevention.
    let revoked_token = workers
        .issue_enrollment_token(&remote.id, 60_000, 1_000_000)
        .await?;
    assert!(
        workers
            .revoke_enrollment_token(&revoked_token.record.token_hash, 1_000_500)
            .await?
    );
    assert!(
        workers
            .consume_enrollment_token(revoked_token.token.expose_secret(), 1_001_000)
            .await?
            .is_none(),
        "revoked enrollment token must not be consumable"
    );

    let live_token = workers
        .issue_enrollment_token(&remote.id, 60_000, 1_001_000)
        .await?;
    let listed_tokens = workers.list_enrollment_tokens(&remote.id).await?;
    assert!(
        listed_tokens
            .iter()
            .any(|t| t.token_hash == live_token.record.token_hash)
    );
    assert_ne!(
        live_token.record.token_hash,
        live_token.token.expose_secret()
    );

    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let store = Arc::clone(&workers);
        let raw = live_token.token.expose_secret().to_owned();
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            store.consume_enrollment_token(&raw, 1_002_000).await
        }));
    }
    let mut wins = Vec::new();
    for handle in handles {
        if let Some(win) = handle.await?? {
            wins.push(win);
        }
    }
    assert_eq!(wins.len(), 1, "concurrent replay must admit exactly once");
    let enrolled = wins.into_iter().next().unwrap();
    assert_eq!(enrolled.worker.admin_state, WorkerAdminState::Active);

    // Disabled workers reject enrollment token consumption without consuming the token.
    let disabled_worker = workers
        .create_worker(CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: "Disabled Worker".to_owned(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state: WorkerAdminState::Disabled,
            node_policy: NodePolicy::default(),
            cost_config_json: None,
        })
        .await?;
    let disabled_token = workers
        .issue_enrollment_token(&disabled_worker.id, 60_000, 1_002_000)
        .await?;
    assert!(
        workers
            .consume_enrollment_token(disabled_token.token.expose_secret(), 1_002_500)
            .await
            .is_err()
    );
    // Token remains unconsumed when worker is re-enabled.
    workers
        .update_worker(
            &disabled_worker.id,
            UpdateWorker {
                admin_state: Some(WorkerAdminState::Pending),
                ..Default::default()
            },
        )
        .await?;
    assert!(
        workers
            .consume_enrollment_token(disabled_token.token.expose_secret(), 1_003_000)
            .await?
            .is_some()
    );

    // 目标已更新、源状态不符时也必须回滚。两条并发切换最多一条能占用同一源节点。
    let target = &disabled_worker.id;
    workers
        .update_worker(
            target,
            UpdateWorker {
                admin_state: Some(WorkerAdminState::Disabled),
                ..Default::default()
            },
        )
        .await?;
    for invalid in [&sidecar1.id, target, &String::from("absent")] {
        assert!(
            workers
                .switch_remote_worker(invalid, target)
                .await?
                .is_none()
        );
        assert_eq!(
            workers.get_worker(target).await?.unwrap().admin_state,
            WorkerAdminState::Disabled
        );
    }
    let (a, b) = tokio::join!(
        workers.switch_remote_worker(&remote.id, target),
        workers.switch_remote_worker(&remote.id, target),
    );
    assert_ne!(a?.is_some(), b?.is_some());
    assert_eq!(
        workers.get_worker(&remote.id).await?.unwrap().admin_state,
        WorkerAdminState::Disabled
    );
    assert_eq!(
        workers.get_worker(target).await?.unwrap().admin_state,
        WorkerAdminState::Active
    );
    assert!(
        workers
            .switch_remote_worker(target, &remote.id)
            .await?
            .is_some()
    );
    workers.revoke_all_worker_credentials(target).await?;
    assert!(
        workers
            .switch_remote_worker(&remote.id, target)
            .await?
            .is_none()
    );
    assert_eq!(
        workers.get_worker(&remote.id).await?.unwrap().admin_state,
        WorkerAdminState::Active
    );

    // 4. Credential verification + 5-minute dual-key rotation + confirmation + revocation.
    let cred1 = enrolled.credential;
    let verified1 = workers
        .verify_worker_credential(cred1.credential.expose_secret(), 1_005_000, true)
        .await?
        .expect("initial credential verifies");
    assert_eq!(verified1.worker.id, remote.id);
    assert_eq!(verified1.credential.last_used_at, Some(1_005_000));
    assert!(
        workers
            .verify_worker_credential("swk_invalid.wrong", 1_005_000, false)
            .await?
            .is_none()
    );
    assert!(
        workers
            .verify_worker_credential(
                &format!("swk_{}.wrong-secret", cred1.record.key_id),
                1_005_000,
                false
            )
            .await?
            .is_none()
    );

    let grace_ms = 300_000;
    let cred2 = workers
        .rotate_worker_credential(&remote.id, grace_ms, 1_010_000)
        .await?;
    assert_ne!(cred2.record.key_id, cred1.record.key_id);
    // Both old retiring key (within grace window) and new active key verify.
    assert!(
        workers
            .verify_worker_credential(cred1.credential.expose_secret(), 1_309_999, false)
            .await?
            .is_some()
    );
    assert!(
        workers
            .verify_worker_credential(cred2.credential.expose_secret(), 1_309_999, false)
            .await?
            .is_some()
    );
    // Past grace expiry, retiring key stops verifying.
    assert!(
        workers
            .verify_worker_credential(cred1.credential.expose_secret(), 1_310_000, false)
            .await?
            .is_none()
    );

    // Rotate again + explicit confirmation revokes retiring key immediately.
    let cred3 = workers
        .rotate_worker_credential(&remote.id, grace_ms, 1_020_000)
        .await?;
    assert!(
        workers
            .confirm_worker_credential_rotation(&remote.id, &cred3.record.key_id)
            .await?
    );
    assert!(
        workers
            .verify_worker_credential(cred2.credential.expose_secret(), 1_020_100, false)
            .await?
            .is_none()
    );
    assert!(
        workers
            .verify_worker_credential(cred3.credential.expose_secret(), 1_020_100, false)
            .await?
            .is_some()
    );

    // Re-enrolling a Revoked worker transitions back to Active and revokes old credentials.
    workers
        .update_worker(
            &remote.id,
            UpdateWorker {
                admin_state: Some(WorkerAdminState::Revoked),
                ..Default::default()
            },
        )
        .await?;
    let rebind_token = workers
        .issue_enrollment_token(&remote.id, 60_000, 1_030_000)
        .await?;
    let rebound = workers
        .consume_enrollment_token(rebind_token.token.expose_secret(), 1_031_000)
        .await?
        .expect("rebind succeeds for revoked worker");
    assert_eq!(rebound.worker.admin_state, WorkerAdminState::Active);
    assert!(
        workers
            .verify_worker_credential(cred3.credential.expose_secret(), 1_031_100, false)
            .await?
            .is_none(),
        "prior credentials must be revoked when rebinding a worker"
    );

    assert_eq!(workers.revoke_all_worker_credentials(&remote.id).await?, 1);
    assert!(
        workers
            .verify_worker_credential(
                rebound.credential.credential.expose_secret(),
                1_032_000,
                false
            )
            .await?
            .is_none()
    );

    // 5. Worker models sync + uninstall drift + operational overrides preservation.
    let model_a = ReportedWorkerModel {
        engine_id: "llama.cpp".to_owned(),
        model_id: "qwen3-8b".to_owned(),
        install_state: ModelInstallState::Ready,
        capabilities: ModelCapabilityMetadata {
            supported_purposes: vec![ModelPurposeKind::AudioSpeech],
            supports_streaming: true,
            ..Default::default()
        },
        source: Some(ModelSourceMetadata {
            source_kind: ModelSourceKind::HuggingFace,
            source_repo: Some("Qwen/Qwen3-8B-GGUF".to_owned()),
            source_revision: None,
            license_id: None,
            license_class: None,
            gated: false,
            manifest_digest: None,
        }),
        disk_bytes: 5_000_000_000,
        last_reported_at: 1_040_000,
    };
    let model_b = ReportedWorkerModel {
        engine_id: "whisper.cpp".to_owned(),
        model_id: "large-v3".to_owned(),
        install_state: ModelInstallState::Ready,
        capabilities: ModelCapabilityMetadata {
            supported_purposes: vec![ModelPurposeKind::AudioTranscription],
            supports_timestamps: true,
            ..Default::default()
        },
        source: None,
        disk_bytes: 3_000_000_000,
        last_reported_at: 1_040_000,
    };
    let synced = workers
        .sync_worker_models(&remote.id, &[model_a.clone(), model_b.clone()], 1_040_000)
        .await?;
    assert_eq!(synced.len(), 2);

    let patched_model = workers
        .update_worker_model_operations(
            &remote.id,
            "llama.cpp",
            "qwen3-8b",
            UpdateWorkerModelOperations {
                selection_policy: Some(WorkerModelSelectionPolicy::ForceDisabled),
                display_name: Some(Some("Qwen3 Local".to_owned())),
                defaults_json: Some(serde_json::json!({ "temperature": 0.2 })),
                cost_config_json: Some(Some(serde_json::json!({ "per_million_tokens": 0.0 }))),
            },
            1_041_000,
        )
        .await?
        .expect("model exists");
    assert_eq!(
        patched_model.selection_policy,
        WorkerModelSelectionPolicy::ForceDisabled
    );
    assert_eq!(patched_model.display_name.as_deref(), Some("Qwen3 Local"));

    // Uninstall drift: omit `qwen3-8b` from next sync -> marked unavailable while overrides remain.
    let drifted = workers
        .sync_worker_models(&remote.id, &[model_b], 1_042_000)
        .await?;
    let drifted_a = drifted
        .iter()
        .find(|m| m.model_id == "qwen3-8b")
        .expect("unavailable model retained");
    assert_eq!(drifted_a.install_state, ModelInstallState::Unavailable);
    assert_eq!(
        drifted_a.selection_policy,
        WorkerModelSelectionPolicy::ForceDisabled
    );
    assert_eq!(drifted_a.display_name.as_deref(), Some("Qwen3 Local"));
    assert_eq!(
        drifted_a.defaults_json,
        serde_json::json!({ "temperature": 0.2 })
    );

    // 6. Transfer grants: download/upload issuance, atomic consumption, and task revocation.
    let eph_grant = workers
        .issue_transfer_grant(
            IssueTransferGrant::Download {
                worker_id: remote.id.clone(),
                task_id: "task-1".to_owned(),
                principal: Some("user-1".to_owned()),
                source: DownloadTransferSource::EphemeralFile {
                    ephemeral_key: "eph-file-1.wav".to_owned(),
                },
                ttl_ms: 60_000,
            },
            1_050_000,
        )
        .await?;
    assert_eq!(
        eph_grant.record.token_hash,
        token_hash_for_raw(eph_grant.token.expose_secret())
    );
    assert!(
        workers
            .mark_download_transfer_grant_consumed(
                &eph_grant.record.token_hash,
                &remote.id,
                1_051_000
            )
            .await?
            .is_some()
    );
    assert!(
        workers
            .mark_download_transfer_grant_consumed(
                &eph_grant.record.token_hash,
                &remote.id,
                1_052_000
            )
            .await?
            .is_none(),
        "download transfer grant can only be consumed once"
    );

    if let Some(artifact_id) = artifact_id_for_download {
        let art_grant = workers
            .issue_transfer_grant(
                IssueTransferGrant::Download {
                    worker_id: remote.id.clone(),
                    task_id: "task-art".to_owned(),
                    principal: Some("user-1".to_owned()),
                    source: DownloadTransferSource::Artifact {
                        artifact_id: artifact_id.to_owned(),
                    },
                    ttl_ms: 60_000,
                },
                1_050_000,
            )
            .await?;
        assert!(
            workers
                .get_transfer_grant_by_token(art_grant.token.expose_secret())
                .await?
                .is_some()
        );
    }

    let upload_grant = workers
        .issue_transfer_grant(
            IssueTransferGrant::Upload {
                worker_id: remote.id.clone(),
                task_id: "task-2".to_owned(),
                principal: "user-1".to_owned(),
                max_bytes: 1024 * 1024,
                allowed_mime_prefixes: vec!["audio/".to_owned()],
                ttl_ms: 60_000,
            },
            1_050_000,
        )
        .await?;
    let consumed_upload = workers
        .consume_upload_transfer_grant(
            &upload_grant.record.token_hash,
            &remote.id,
            "rcpt-123",
            None,
            1_053_000,
        )
        .await?
        .expect("upload grant consumed");
    assert_eq!(consumed_upload.upload_receipt.as_deref(), Some("rcpt-123"));
    assert_eq!(
        workers
            .get_transfer_grant_by_upload_receipt("rcpt-123")
            .await?
            .as_ref()
            .map(|g| g.token_hash.as_str()),
        Some(upload_grant.record.token_hash.as_str())
    );

    let revoked_grant = workers
        .issue_transfer_grant(
            IssueTransferGrant::Download {
                worker_id: remote.id.clone(),
                task_id: "task-cancel".to_owned(),
                principal: None,
                source: DownloadTransferSource::EphemeralFile {
                    ephemeral_key: "eph-cancel.bin".to_owned(),
                },
                ttl_ms: 60_000,
            },
            1_050_000,
        )
        .await?;
    let revoked_res = workers
        .revoke_transfer_grants_for_task(&remote.id, "task-cancel")
        .await?;
    assert_eq!(revoked_res.deleted_count, 1);
    assert_eq!(revoked_res.ephemeral_keys, vec!["eph-cancel.bin"]);
    assert_eq!(
        workers
            .get_transfer_grant_by_hash(&revoked_grant.record.token_hash)
            .await?
            .unwrap()
            .status,
        stravia_worker::TransferGrantStatus::Revoked
    );

    // 7. Engine spec caches & license acceptances.
    workers
        .upsert_engine_spec_cache(UpsertWorkerEngineSpecCache {
            engine_id: "llama.cpp".to_owned(),
            engine_tag: "b5000".to_owned(),
            specs_json: serde_json::json!([{ "id": "qwen3-8b" }]),
            licenses_json: serde_json::json!({ "apache-2.0": { "name": "Apache 2.0" } }),
            etag: Some("W/\"123\"".to_owned()),
            source_kind: EngineSpecSourceKind::GithubUpstream,
            fetched_at: 1_060_000,
        })
        .await?;
    let latest_spec = workers
        .get_latest_engine_spec_cache("llama.cpp")
        .await?
        .expect("latest spec cache");
    assert_eq!(latest_spec.engine_tag, "b5000");

    let acceptance = workers
        .record_model_license_acceptance("hf:Qwen/Qwen3-8B", "apache-2.0", "admin", 1_065_000)
        .await?;
    assert_eq!(acceptance.accepted_by, "admin");
    assert!(
        workers
            .get_model_license_acceptance("hf:Qwen/Qwen3-8B", "apache-2.0")
            .await?
            .is_some()
    );
    assert_eq!(
        workers
            .list_model_license_acceptances(Some("hf:Qwen/Qwen3-8B"))
            .await?
            .len(),
        1
    );

    // 8. Model download jobs: secret redaction rejection, active uniqueness, transitions, progress.
    assert!(
        workers
            .create_download_job(
                CreateWorkerModelDownloadJob {
                    worker_id: remote.id.clone(),
                    engine_id: "llama.cpp".to_owned(),
                    worker_model_id: "secret-check".to_owned(),
                    request_spec_json: serde_json::json!({ "hf_token": "hf_secret" }),
                    total_bytes: 100,
                    selected_mirror: None,
                },
                1_070_000
            )
            .await
            .is_err(),
        "download job must refuse persisting secrets inside request_spec_json"
    );

    let input = CreateWorkerModelDownloadJob {
        worker_id: remote.id.clone(),
        engine_id: "llama.cpp".to_owned(),
        worker_model_id: "qwen3-8b".to_owned(),
        request_spec_json: serde_json::json!({ "repo": "Qwen/Qwen3-8B-GGUF" }),
        total_bytes: 1000,
        selected_mirror: None,
    };
    let pair = tokio::join!(
        workers.create_download_job(input.clone(), 1_070_000),
        workers.create_download_job(input.clone(), 1_070_000)
    );
    let (job, conflict) = match pair {
        (Ok(job), Err(error)) | (Err(error), Ok(job)) => {
            (job, error.downcast::<ResourceInUseError>()?)
        }
        _ => anyhow::bail!("expected one accepted download and one resource_in_use conflict"),
    };
    assert_eq!(conflict.code(), "resource_in_use");
    assert_eq!(conflict.blockers[0].id, job.id);
    assert_eq!(conflict.blockers[0].kind, "model_download_job");

    let running = workers
        .transition_download_job(
            &job.id,
            TransitionDownloadJob {
                expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                next_status: WorkerDownloadJobStatus::Running,
                stage: Some(Some(WorkerDownloadJobStage::Downloading)),
                downloaded_bytes: None,
                total_bytes: None,
                selected_mirror: Some(Some("https://hf-mirror.com".to_owned())),
                increment_retry_count: false,
                error_code: None,
                error_message: None,
            },
            1_071_000,
        )
        .await?
        .expect("running job");
    assert_eq!(running.status, WorkerDownloadJobStatus::Running);
    let progressed = workers
        .update_download_job_progress(
            &job.id,
            UpdateDownloadJobProgress {
                stage: Some(WorkerDownloadJobStage::Downloading),
                downloaded_bytes: 500,
                total_bytes: Some(1000),
                selected_mirror: None,
            },
            1_072_000,
        )
        .await?
        .expect("progressed");
    assert_eq!(progressed.downloaded_bytes, 500);

    let failed = workers
        .transition_download_job(
            &job.id,
            TransitionDownloadJob {
                expected_statuses: vec![WorkerDownloadJobStatus::Running],
                next_status: WorkerDownloadJobStatus::Failed,
                stage: None,
                downloaded_bytes: None,
                total_bytes: None,
                selected_mirror: None,
                increment_retry_count: false,
                error_code: Some(Some("network".to_owned())),
                error_message: Some(Some("timeout".to_owned())),
            },
            1_073_000,
        )
        .await?
        .unwrap();
    assert_eq!(failed.finished_at, Some(1_073_000));

    let retry = TransitionDownloadJob {
        expected_statuses: vec![WorkerDownloadJobStatus::Failed],
        next_status: WorkerDownloadJobStatus::Queued,
        stage: Some(Some(WorkerDownloadJobStage::Preflight)),
        downloaded_bytes: None,
        total_bytes: None,
        selected_mirror: None,
        increment_retry_count: true,
        error_code: Some(None),
        error_message: Some(None),
    };
    let active = workers
        .create_download_job(input.clone(), 1_073_100)
        .await?;
    let conflict = workers
        .transition_download_job(&job.id, retry.clone(), 1_073_200)
        .await
        .unwrap_err()
        .downcast::<ResourceInUseError>()?;
    assert_eq!(conflict.code(), "resource_in_use");
    assert_eq!(conflict.blockers[0].id, active.id);
    let unchanged = workers.get_download_job(&job.id).await?.unwrap();
    assert_eq!(unchanged.status, WorkerDownloadJobStatus::Failed);
    assert_eq!(unchanged.retry_count, 0);
    workers
        .transition_download_job(
            &active.id,
            TransitionDownloadJob {
                expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                next_status: WorkerDownloadJobStatus::Failed,
                stage: None,
                increment_retry_count: false,
                ..retry.clone()
            },
            1_073_300,
        )
        .await?
        .unwrap();
    let (one, two) = tokio::join!(
        workers.transition_download_job(&job.id, retry.clone(), 1_074_000),
        workers.transition_download_job(&job.id, retry.clone(), 1_074_000)
    );
    let retried = match (one?, two?) {
        (Some(job), None) | (None, Some(job)) => job,
        _ => anyhow::bail!("concurrent retries must reactivate a failed job exactly once"),
    };
    assert_eq!(retried.retry_count, 1);
    assert_eq!(retried.finished_at, None);

    let retried_running = workers
        .transition_download_job(
            &job.id,
            TransitionDownloadJob {
                expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                next_status: WorkerDownloadJobStatus::Running,
                stage: Some(Some(WorkerDownloadJobStage::Downloading)),
                downloaded_bytes: None,
                total_bytes: None,
                selected_mirror: None,
                increment_retry_count: false,
                error_code: None,
                error_message: None,
            },
            1_074_500,
        )
        .await?
        .unwrap();
    assert_eq!(retried_running.status, WorkerDownloadJobStatus::Running);

    let completed = workers
        .transition_download_job(
            &job.id,
            TransitionDownloadJob {
                expected_statuses: vec![WorkerDownloadJobStatus::Running],
                next_status: WorkerDownloadJobStatus::Completed,
                stage: Some(Some(WorkerDownloadJobStage::Committing)),
                downloaded_bytes: Some(1000),
                total_bytes: None,
                selected_mirror: None,
                increment_retry_count: false,
                error_code: None,
                error_message: None,
            },
            1_075_000,
        )
        .await?
        .unwrap();
    assert_eq!(completed.finished_at, Some(1_075_000));
    assert!(
        workers
            .transition_download_job(
                &job.id,
                TransitionDownloadJob {
                    expected_statuses: vec![WorkerDownloadJobStatus::Completed],
                    next_status: WorkerDownloadJobStatus::Running,
                    stage: None,
                    downloaded_bytes: None,
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count: false,
                    error_code: None,
                    error_message: None,
                },
                1_076_000,
            )
            .await
            .is_err(),
        "terminal completed job cannot transition back to running"
    );

    // 同模型没有活跃行时，重试旧任务与新入队必须竞争同一个名额。
    let (requeue, enqueue) = tokio::join!(
        workers.transition_download_job(&active.id, retry.clone(), 1_077_000),
        workers.create_download_job(input, 1_077_000)
    );
    let (winner, conflict, terminal_count) = match (requeue, enqueue) {
        (Ok(Some(job)), Err(error)) => (job, error, 2),
        (Err(error), Ok(job)) => (job, error, 3),
        _ => anyhow::bail!("expected exactly one active download"),
    };
    assert_eq!(
        conflict.downcast::<ResourceInUseError>()?.blockers[0].id,
        winner.id
    );
    workers
        .transition_download_job(
            &winner.id,
            TransitionDownloadJob {
                expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                next_status: WorkerDownloadJobStatus::Cancelled,
                stage: None,
                increment_retry_count: false,
                ..retry
            },
            1_078_000,
        )
        .await?
        .unwrap();

    // 9. Bounded sweeps (LIMIT + ephemeral_keys + retention).
    let swept_tokens = workers
        .sweep_expired_enrollment_tokens(2_000_000, 1_900_000, 1)
        .await?;
    assert_eq!(swept_tokens, 1);
    assert!(
        workers
            .sweep_expired_enrollment_tokens(2_000_000, 1_900_000, 100)
            .await?
            >= 1
    );
    let swept_grants = workers
        .sweep_expired_transfer_grants(2_000_000, 1_900_000, 100)
        .await?;
    assert!(swept_grants.deleted_count >= 3);
    assert!(
        swept_grants
            .ephemeral_keys
            .contains(&"eph-file-1.wav".to_owned())
    );
    assert!(
        swept_grants
            .ephemeral_keys
            .contains(&"eph-cancel.bin".to_owned())
    );
    assert!(
        workers
            .sweep_expired_worker_credentials(2_000_000, 1_900_000, 100)
            .await?
            >= 1
    );
    assert_eq!(
        workers.sweep_terminal_download_jobs(2_000_000, 100).await?,
        terminal_count
    );

    // 9b. Worker telemetry 1m buckets: upsert, additive merge, nullable CPU/GPU, range query, bounded sweep.
    let t_m0 = 1_200_000_i64; // divisible by 60_000
    let t_m1 = t_m0 + 60_000;
    let t_m2 = t_m0 + 120_000;
    let gib = 1024 * 1024 * 1024_u64;
    let b_m0_a = stravia_worker::WorkerTelemetryBucketRecord {
        worker_id: remote.id.clone(),
        bucket_start_ms: t_m0,
        sample_count: 2,
        vram_total_bytes: Some(24 * gib),
        vram_used_bytes_sum: Some(12 * gib),
        vram_used_bytes_max: Some(8 * gib),
        vram_sample_count: 2,
        gpu_utilization_percent_sum: Some(60.0),
        gpu_utilization_percent_max: Some(40.0),
        gpu_utilization_sample_count: 2,
        gpu_temperature_celsius_sum: Some(110.0),
        gpu_temperature_celsius_max: Some(58.0),
        gpu_temperature_sample_count: 2,
        ram_total_bytes: Some(64 * gib),
        ram_used_bytes_sum: Some(32 * gib),
        ram_used_bytes_max: Some(18 * gib),
        ram_sample_count: 2,
        cpu_utilization_percent_sum: None,
        cpu_utilization_percent_max: None,
        cpu_utilization_sample_count: 0,
        disk_total_bytes: Some(500 * gib),
        disk_available_bytes_min: Some(300 * gib),
        slots_total_max: 4,
        slots_used_sum: 3,
        slots_used_max: 2,
        active_tasks_sum: 2,
        active_tasks_max: 1,
        queued_tasks_sum: 1,
        queued_tasks_max: 1,
        active_downloads_max: 0,
        updated_at: t_m0 + 30_000,
        gpu_devices: vec![
            stravia_worker::WorkerTelemetryGpuBucketRecord {
                device_id: "gpu-0".to_owned(),
                vram_total_bytes: Some(12 * gib),
                vram_used_bytes_sum: Some(8 * gib),
                vram_used_bytes_max: Some(5 * gib),
                vram_sample_count: 2,
                gpu_utilization_percent_sum: Some(60.0),
                gpu_utilization_percent_max: Some(40.0),
                gpu_utilization_sample_count: 2,
                gpu_temperature_celsius_sum: Some(110.0),
                gpu_temperature_celsius_max: Some(58.0),
                gpu_temperature_sample_count: 2,
            },
            stravia_worker::WorkerTelemetryGpuBucketRecord {
                device_id: "gpu-1".to_owned(),
                vram_total_bytes: Some(12 * gib),
                vram_used_bytes_sum: Some(4 * gib),
                vram_used_bytes_max: Some(3 * gib),
                vram_sample_count: 2,
                gpu_utilization_percent_sum: Some(20.0),
                gpu_utilization_percent_max: Some(15.0),
                gpu_utilization_sample_count: 2,
                gpu_temperature_celsius_sum: Some(90.0),
                gpu_temperature_celsius_max: Some(46.0),
                gpu_temperature_sample_count: 2,
            },
        ],
    };
    let b_m0_b = stravia_worker::WorkerTelemetryBucketRecord {
        worker_id: remote.id.clone(),
        bucket_start_ms: t_m0,
        sample_count: 1,
        vram_total_bytes: Some(24 * gib),
        vram_used_bytes_sum: Some(10 * gib),
        vram_used_bytes_max: Some(10 * gib),
        vram_sample_count: 1,
        gpu_utilization_percent_sum: Some(90.0),
        gpu_utilization_percent_max: Some(90.0),
        gpu_utilization_sample_count: 1,
        gpu_temperature_celsius_sum: Some(72.0),
        gpu_temperature_celsius_max: Some(72.0),
        gpu_temperature_sample_count: 1,
        ram_total_bytes: Some(64 * gib),
        ram_used_bytes_sum: Some(20 * gib),
        ram_used_bytes_max: Some(20 * gib),
        ram_sample_count: 1,
        cpu_utilization_percent_sum: Some(55.5),
        cpu_utilization_percent_max: Some(55.5),
        cpu_utilization_sample_count: 1,
        disk_total_bytes: Some(500 * gib),
        disk_available_bytes_min: Some(280 * gib),
        slots_total_max: 4,
        slots_used_sum: 4,
        slots_used_max: 4,
        active_tasks_sum: 3,
        active_tasks_max: 3,
        queued_tasks_sum: 2,
        queued_tasks_max: 2,
        active_downloads_max: 1,
        updated_at: t_m0 + 45_000,
        gpu_devices: vec![
            stravia_worker::WorkerTelemetryGpuBucketRecord {
                device_id: "gpu-0".to_owned(),
                vram_total_bytes: Some(12 * gib),
                vram_used_bytes_sum: Some(6 * gib),
                vram_used_bytes_max: Some(6 * gib),
                vram_sample_count: 1,
                gpu_utilization_percent_sum: Some(90.0),
                gpu_utilization_percent_max: Some(90.0),
                gpu_utilization_sample_count: 1,
                gpu_temperature_celsius_sum: Some(72.0),
                gpu_temperature_celsius_max: Some(72.0),
                gpu_temperature_sample_count: 1,
            },
            stravia_worker::WorkerTelemetryGpuBucketRecord {
                device_id: "gpu-1".to_owned(),
                vram_total_bytes: Some(12 * gib),
                vram_used_bytes_sum: Some(4 * gib),
                vram_used_bytes_max: Some(4 * gib),
                vram_sample_count: 1,
                gpu_utilization_percent_sum: Some(30.0),
                gpu_utilization_percent_max: Some(30.0),
                gpu_utilization_sample_count: 1,
                gpu_temperature_celsius_sum: Some(50.0),
                gpu_temperature_celsius_max: Some(50.0),
                gpu_temperature_sample_count: 1,
            },
        ],
    };
    let b_m1 = stravia_worker::WorkerTelemetryBucketRecord {
        bucket_start_ms: t_m1,
        updated_at: t_m1 + 15_000,
        ..b_m0_a.clone()
    };
    let b_m2 = stravia_worker::WorkerTelemetryBucketRecord {
        bucket_start_ms: t_m2,
        updated_at: t_m2 + 15_000,
        ..b_m0_b.clone()
    };

    workers.upsert_worker_telemetry_bucket(&b_m0_a).await?;
    workers.upsert_worker_telemetry_bucket(&b_m0_b).await?;
    workers.upsert_worker_telemetry_bucket(&b_m1).await?;
    workers.upsert_worker_telemetry_bucket(&b_m2).await?;

    let listed = workers
        .list_worker_telemetry_buckets(&remote.id, t_m0, t_m1)
        .await?;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].bucket_start_ms, t_m0);
    assert_eq!(listed[0].sample_count, 3);
    assert_eq!(listed[0].vram_used_bytes_sum, Some(22 * gib));
    assert_eq!(listed[0].vram_used_bytes_max, Some(10 * gib));
    assert_eq!(listed[0].vram_sample_count, 3);
    assert_eq!(listed[0].gpu_utilization_percent_sum, Some(150.0));
    assert_eq!(listed[0].gpu_utilization_percent_max, Some(90.0));
    assert_eq!(listed[0].gpu_temperature_celsius_max, Some(72.0));
    assert_eq!(listed[0].cpu_utilization_percent_sum, Some(55.5));
    assert_eq!(listed[0].cpu_utilization_percent_max, Some(55.5));
    assert_eq!(listed[0].cpu_utilization_sample_count, 1);
    assert_eq!(listed[0].disk_available_bytes_min, Some(280 * gib));
    assert_eq!(listed[0].slots_used_max, 4);
    assert_eq!(listed[0].active_tasks_max, 3);
    assert_eq!(listed[0].active_downloads_max, 1);
    assert_eq!(listed[0].gpu_devices.len(), 2);
    assert_eq!(listed[0].gpu_devices[0].device_id, "gpu-0");
    assert_eq!(listed[0].gpu_devices[0].vram_used_bytes_sum, Some(14 * gib));
    assert_eq!(listed[0].gpu_devices[0].vram_used_bytes_max, Some(6 * gib));
    assert_eq!(listed[0].gpu_devices[0].vram_sample_count, 3);
    assert_eq!(
        listed[0].gpu_devices[0].gpu_utilization_percent_sum,
        Some(150.0)
    );
    assert_eq!(
        listed[0].gpu_devices[0].gpu_utilization_percent_max,
        Some(90.0)
    );
    assert_eq!(
        listed[0].gpu_devices[0].gpu_temperature_celsius_max,
        Some(72.0)
    );
    assert_eq!(listed[0].gpu_devices[1].device_id, "gpu-1");
    assert_eq!(listed[0].gpu_devices[1].vram_used_bytes_sum, Some(8 * gib));
    assert_eq!(listed[0].gpu_devices[1].vram_used_bytes_max, Some(4 * gib));
    assert_eq!(
        listed[0].gpu_devices[1].gpu_utilization_percent_max,
        Some(30.0)
    );
    assert_eq!(
        listed[0].gpu_devices[1].gpu_temperature_celsius_max,
        Some(50.0)
    );

    // Bounded sweep: only 1 of 2 buckets before t_m2 deleted on limit=1, then remaining 1 deleted.
    assert_eq!(workers.sweep_worker_telemetry_buckets(t_m2, 1).await?, 1);
    assert_eq!(workers.sweep_worker_telemetry_buckets(t_m2, 10).await?, 1);
    let remaining = workers
        .list_worker_telemetry_buckets(&remote.id, t_m0, t_m2)
        .await?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].bucket_start_ms, t_m2);

    // 10. Delete guard blocker propagation + cascade delete.
    struct BlockingGuard;
    #[async_trait]
    impl WorkerDeleteGuard for BlockingGuard {
        async fn check_delete(&self, worker_id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
            Ok(vec![ResourceBlocker {
                kind: "extension_session".to_owned(),
                id: format!("ext-{worker_id}"),
                label: "Active Extension Session".to_owned(),
                detail: Some("busy".to_owned()),
            }])
        }
    }

    let err = workers
        .delete_worker(&remote.id, &BlockingGuard)
        .await
        .expect_err("guard blocker must prevent deletion");
    let in_use = err
        .downcast_ref::<ResourceInUseError>()
        .expect("must return ResourceInUseError");
    assert_eq!(in_use.blockers.len(), 1);
    assert_eq!(in_use.blockers[0].kind, "extension_session");

    assert!(
        workers
            .delete_worker(&remote.id, &stravia_worker::NoopWorkerDeleteGuard)
            .await?
    );
    assert!(
        !workers
            .delete_worker(&remote.id, &stravia_worker::NoopWorkerDeleteGuard)
            .await?
    );
    assert!(workers.get_worker(&remote.id).await?.is_none());
    assert!(
        workers
            .list_worker_telemetry_buckets(&remote.id, 0, i64::MAX)
            .await?
            .is_empty(),
        "deleting a worker must cascade-delete its telemetry buckets"
    );

    Ok(())
}

#[cfg(test)]
pub(crate) async fn verify_audio_transcript_derivative_storage_contract(
    store: &dyn AudioTranscriptDerivativeStore,
    source_artifact_id: &str,
    derivative_artifact_id: &str,
    second_derivative_artifact_id: &str,
) -> anyhow::Result<()> {
    use stravia_worker::UpsertAudioTranscriptDerivative;

    assert!(
        store
            .insert_ignore(UpsertAudioTranscriptDerivative {
                source_artifact_id: source_artifact_id.to_owned(),
                stt_route_id: "whisper-route".to_owned(),
                params_hash: "params-abc".to_owned(),
                principal: "principal-a".to_owned(),
                derivative_artifact_id: derivative_artifact_id.to_owned(),
                audio_duration_ms: Some(12_345),
                created_at: 1_000_000,
            })
            .await?
    );
    assert!(
        !store
            .insert_ignore(UpsertAudioTranscriptDerivative {
                source_artifact_id: source_artifact_id.to_owned(),
                stt_route_id: "whisper-route".to_owned(),
                params_hash: "params-abc".to_owned(),
                principal: "principal-a".to_owned(),
                derivative_artifact_id: second_derivative_artifact_id.to_owned(),
                audio_duration_ms: Some(99_999),
                created_at: 2_000_000,
            })
            .await?,
        "insert_ignore must preserve existing transcript derivative on key conflict"
    );

    let found_a = store
        .find_derivative(
            "principal-a",
            source_artifact_id,
            "whisper-route",
            "params-abc",
        )
        .await?
        .expect("derivative visible to owning principal");
    assert_eq!(found_a.derivative_artifact_id, derivative_artifact_id);
    assert_eq!(found_a.audio_duration_ms, Some(12_345));

    assert!(
        store
            .find_derivative(
                "principal-b",
                source_artifact_id,
                "whisper-route",
                "params-abc"
            )
            .await?
            .is_none(),
        "transcript derivative lookup must be isolated by principal"
    );

    assert_eq!(store.purge_principal("principal-b").await?, 0);
    assert_eq!(store.purge_principal("principal-a").await?, 1);
    assert!(
        store
            .find_derivative(
                "principal-a",
                source_artifact_id,
                "whisper-route",
                "params-abc"
            )
            .await?
            .is_none()
    );

    Ok(())
}

pub trait Storage: WorkerStorage + Send + Sync {
    fn prompt_admissions(&self) -> Arc<dyn PromptAdmissionStore>;
    fn vendor_plugins(&self) -> &crate::plugin::PluginStore;
    fn providers(&self) -> &dyn ProviderStore;
    fn web_providers(&self) -> Option<&dyn WebProviderStore> {
        None
    }
    fn routes(&self) -> &dyn RouteStore;
    fn fingerprints(&self) -> &dyn super::FingerprintStore;
    fn provider_models(&self) -> &dyn ProviderModelStore;
    fn audio_transcript_derivatives(&self) -> &dyn AudioTranscriptDerivativeStore;
    fn money(&self) -> &dyn MoneyStore {
        &UNSUPPORTED_MONEY
    }
    fn projects(&self) -> Option<&dyn ProjectStore> {
        None
    }
    fn api_keys(&self) -> Option<&dyn ApiKeyStore> {
        None
    }
    fn auth(&self) -> Option<&dyn AuthAccessStore> {
        None
    }
    fn admin_identity(&self) -> Option<&dyn AdminIdentityStore> {
        None
    }
    /// 独立 CLI 授权的权威存储；没有持久化支持的宿主不开放授权。
    fn cli_grants(&self) -> Option<&dyn super::cli_grants::CliGrantStore> {
        None
    }
    fn usage_stats(&self) -> &dyn UsageStatsStore;
    fn oauth_credentials(&self) -> &dyn OAuthCredentialStore;
    fn bootstrap(&self) -> &dyn StorageBootstrap;
}

pub type DynStorage = Arc<dyn Storage>;
