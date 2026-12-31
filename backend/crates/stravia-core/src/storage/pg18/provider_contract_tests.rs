use super::Pg18DomainStore;
use crate::db::models::{
    CreateProviderRecord, Provider, ProviderCredentialVersion, UpdateProvider,
    UpsertOAuthCredential,
};
use crate::storage::traits::{ProviderConnectionCheckWrite, ProviderStore};
use stravia_core_test_support::Pg18V2TestDb;
#[tokio::test]
#[ignore = "pg18"]
async fn oauth_binding_generation() -> anyhow::Result<()> {
    let isolated = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let storage = Pg18DomainStore::new(isolated.pool().clone());
    let store = storage.providers();
    let result = async {
        let provider = create_provider(store, "oauth-recovery").await?;
        let oauth = storage.oauth_credentials();
        crate::storage::traits::verify_oauth_binding_generation(store, oauth, &provider.id).await
    }
    .await;
    isolated.cleanup().await?;
    result
}

#[tokio::test]
#[ignore = "pg18"]
async fn oauth_refresh_recovery_storage_contract() -> anyhow::Result<()> {
    let isolated = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let storage = Pg18DomainStore::new(isolated.pool().clone());
    let store = storage.providers();
    let result = async {
        let provider = create_provider(store, "oauth-recovery").await?;
        let oauth = storage.oauth_credentials();
        crate::storage::traits::verify_oauth_refresh_recovery_storage_contract(oauth, &provider.id)
            .await
    }
    .await;
    isolated.cleanup().await?;
    result
}

#[tokio::test]
#[ignore = "pg18"]
async fn appeal_hold_storage_contract() -> anyhow::Result<()> {
    let isolated = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let storage = Pg18DomainStore::new(isolated.pool().clone());
    let store = storage.providers();
    let result = async {
        let provider = create_provider(store, "appeal").await?;
        crate::storage::traits::verify_appeal_hold_storage_contract(store, provider).await
    }
    .await;
    isolated.cleanup().await?;
    result
}

#[tokio::test]
#[ignore = "pg18"]
async fn model_allowance_suspension_storage_contract() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let storage = Pg18DomainStore::new(db.pool().clone());
    let result = async {
        let provider = create_provider(storage.providers(), "model-suspension").await?;
        let other = create_provider(storage.providers(), "model-suspension-other").await?;
        crate::storage::traits::verify_model_allowance_suspension_storage_contract(
            storage.providers(),
            &storage,
            &provider.id,
            &other.id,
        )
        .await
    }
    .await;
    db.cleanup().await?;
    result
}

#[tokio::test]
#[ignore = "pg18"]
async fn allowance_suspension_storage_contract() -> anyhow::Result<()> {
    let isolated = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let storage = Pg18DomainStore::new(isolated.pool().clone());
    let store = storage.providers();
    let result = async {
        let provider = create_provider(store, "allowance").await?;
        let oauth = storage.oauth_credentials();
        crate::storage::traits::verify_allowance_storage_contract(store, oauth, provider).await
    }
    .await;
    isolated.cleanup().await?;
    result
}

async fn create_provider(store: &dyn ProviderStore, name: &str) -> anyhow::Result<Provider> {
    store
        .create(CreateProviderRecord {
            name: name.into(),
            vendor: Some("openai".into()),
            protocol: "openai-compatible".into(),
            base_url: "https://example.com".into(),
            preset_key: None,
            channel: None,
            models_source: None,
            static_models: None,
            api_key: "key".into(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
}

#[tokio::test]
#[ignore = "pg18"]
async fn provider_rpm_patch_and_orphan_cleanup() -> anyhow::Result<()> {
    let isolated = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let storage = Pg18DomainStore::new(isolated.pool().clone());
    let result=async {
        let store=storage.providers();
        let provider=create_provider(store,"limited").await?;
        let id=&provider.id;
        assert_eq!(provider.rpm_limit,None);
        let patch=|rpm_limit| UpdateProvider{rpm_limit,..Default::default()};
        assert!(store.update(id,patch(Some(Some(0)))).await.is_err());
        store.update(id,patch(Some(Some(20)))).await?;
        assert_eq!(store.update(id,patch(None)).await?.rpm_limit,Some(20));
        assert_eq!(store.update(id,patch(Some(None))).await?.rpm_limit,None);
        let settings=storage.settings();
        let key=crate::rpm::SETTINGS_KEY;
        let raw = serde_json::json!({"destinations":[
            {"provider_id":id,"model":"a","rpm_limit":20},
            {"provider_id":"other","model":"b","rpm_limit":1000},
            {"provider_id":"","worker_id":"w","worker_engine_id":"engine","model":"a","rpm_limit":30}
        ]}).to_string();
        let revision=crate::rpm::RpmConfig::revision_key();
        assert!(settings.publish_revision(&revision,None,"1",&[(key,&raw)]).await?);
        let changes = [(key, raw.as_str())];
        let ((), published) = tokio::try_join!(
            store.delete(id),
            settings.publish_revision(&revision, Some("1"), "2", &changes)
        )?;
        // 表单先提交则删除在新版本上清理；删除先提交则表单必须冲突。
        let version = if published { "3" } else { "2" };
        assert_eq!(settings.get(&revision).await?.as_deref(), Some(version));
        // 删除提交后，先前打开的表单即使带完整旧配置也不能复活孤儿。
        assert!(!settings.publish_revision(&revision,Some("1"),"2",&[(key,&raw)]).await?);
        let config=crate::rpm::RpmConfig::from_setting(settings.get(key).await?.as_deref())?;
        assert_eq!(config.destinations.len(),2);
        assert_eq!(config.destinations[0].provider_id,"other");
        assert_eq!(config.destinations[1].worker_id.as_deref(),Some("w"));
        Ok(())
    }.await;
    isolated.cleanup().await?;
    result
}

#[tokio::test]
#[ignore = "pg18"]
async fn postgres_credential_invalid_lifecycle() -> anyhow::Result<()> {
    let isolated = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let storage = Pg18DomainStore::new(isolated.pool().clone());
    let store = storage.providers();
    let result = async {
        let provider = create_provider(store, "p1").await?;

        // 代际不匹配 → 不标记
        assert!(
            !store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision + 1,
                        oauth_status_version: None,
                    },
                )
                .await?
        );
        // 代际匹配 → 标记
        assert!(
            store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision,
                        oauth_status_version: None,
                    },
                )
                .await?
        );
        assert!(
            store
                .credential_invalid_provider_ids()
                .await?
                .contains(&provider.id)
        );

        let invalid = store.get(&provider.id).await?.expect("provider");
        assert!(
            store
                .record_test_result(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: invalid.revision,
                        oauth_status_version: None,
                    },
                    ProviderConnectionCheckWrite {
                        success: true,
                        credentials_verified: false
                    },
                )
                .await?
        );
        let endpoint_only = store.get(&provider.id).await?.expect("provider");
        assert!(endpoint_only.credential_invalid());
        assert_eq!(endpoint_only.last_test_success, Some(true));
        assert!(endpoint_only.last_test_at.is_some());
        assert!(
            !store
                .record_test_result(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: invalid.revision,
                        oauth_status_version: None,
                    },
                    ProviderConnectionCheckWrite {
                        success: true,
                        credentials_verified: true
                    },
                )
                .await?
        );
        assert!(
            store
                .get(&provider.id)
                .await?
                .expect("provider")
                .credential_invalid()
        );

        // 仅意图字段写入不清除；preserve 回填不清除；凭据写入清除
        let updated = store
            .update(
                &provider.id,
                UpdateProvider {
                    is_enabled: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        assert!(updated.credential_invalid());
        let updated = store
            .update(
                &provider.id,
                UpdateProvider {
                    api_key: Some("rotated".into()),
                    ..Default::default()
                },
            )
            .await?;
        assert!(!updated.credential_invalid());

        // OAuth 版本条件写（upsert 顺带覆盖 timestamptz 绑定路径）
        let oauth = storage.oauth_credentials();
        oauth
            .upsert(
                &provider.id,
                UpsertOAuthCredential {
                    driver_key: "driver".into(),
                    scheme: "authorization_code".into(),
                    access_token: "token".into(),
                    refresh_token: None,
                    expires_at: Some("2025-01-02 03:04:05".into()),
                    resource_url: None,
                    subject_id: None,
                    scopes: None,
                    meta: None,
                },
            )
            .await?;
        let provider = store.get(&provider.id).await?.expect("provider");
        let status_version = oauth
            .get(&provider.id)
            .await?
            .expect("oauth")
            .status_version;
        assert!(
            !store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision,
                        oauth_status_version: Some(status_version + 1),
                    },
                )
                .await?
        );
        assert!(
            store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision,
                        oauth_status_version: Some(status_version),
                    },
                )
                .await?
        );
        let invalid = store.get(&provider.id).await?.expect("provider");
        assert!(
            !store
                .record_test_result(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: invalid.revision,
                        oauth_status_version: Some(status_version + 1),
                    },
                    ProviderConnectionCheckWrite {
                        success: true,
                        credentials_verified: true
                    },
                )
                .await?
        );
        assert!(
            store
                .get(&provider.id)
                .await?
                .expect("provider")
                .credential_invalid()
        );
        assert!(
            store
                .record_test_result(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: invalid.revision,
                        oauth_status_version: Some(status_version),
                    },
                    ProviderConnectionCheckWrite {
                        success: true,
                        credentials_verified: true
                    },
                )
                .await?
        );
        let recovered = store.get(&provider.id).await?.expect("provider");
        assert!(!recovered.credential_invalid());
        assert!(recovered.credential_invalid_at.is_none());
        assert_eq!(recovered.last_test_success, Some(true));
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let cleanup = isolated.cleanup().await;
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "pg18"]
async fn project_readback_failure_rolls_back_write() -> anyhow::Result<()> {
    let isolated = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let storage = Pg18DomainStore::new(isolated.pool().clone());
    let result = async {
        sqlx::query("CREATE FUNCTION remove_written_project() RETURNS trigger AS $$ BEGIN UPDATE projects SET description = 'uncommitted' WHERE is_default; DELETE FROM projects WHERE id = NEW.id; RETURN NULL; END; $$ LANGUAGE plpgsql").execute(isolated.pool().primary()).await?;
        sqlx::query("CREATE TRIGGER remove_after_write AFTER INSERT OR UPDATE ON projects FOR EACH ROW WHEN (NEW.name = 'reject-readback') EXECUTE FUNCTION remove_written_project()").execute(isolated.pool().primary()).await?;
        crate::storage::assert_project_readback_rollback(storage.projects()).await
    }.await;
    isolated.cleanup().await?;
    result
}
