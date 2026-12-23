use super::*;
use crate::GatewayAdminExt;
use serde_json::{Value, json};
use std::{io::Cursor, sync::Arc};
use stravia_core::{Gateway, config::GatewayConfig, storage::MemoryStorage};

fn principal(id: &str) -> AdminPrincipal {
    AdminPrincipal {
        user_id: id.to_owned(),
        session_id: "session".into(),
        username: Some("same-name".into()),
        roles: vec!["admin".into()],
        project_scopes: None,
    }
}

fn upload(owner: &str, revision: &str) -> anyhow::Result<PreferenceUpdate> {
    let mut bytes = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2).write_to(&mut bytes, image::ImageFormat::Png)?;
    Ok(serde_json::from_value(json!({
        "owner": owner, "theme": "dark", "background": "custom",
        "custom": {"previous": null, "value": {
            "revision": revision, "name": "", "position": -100, "highlight": 100,
            "image": {"mime": "image/png", "data": STANDARD.encode(bytes.into_inner())}
        }}
    }))?)
}

async fn gateway(path: &std::path::Path) -> anyhow::Result<Gateway> {
    Gateway::from_storage(
        GatewayConfig {
            data_dir: path.to_owned(),
            catalog_base_url: None,
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(vec![], vec![], vec![])),
    )
    .await
}

#[tokio::test]
async fn isolates_users_and_preserves_preferences_on_rename() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gw = gateway(dir.path()).await?;
    let admin = gw.admin();
    let mut alice = principal("a");
    let bob = principal("a:image");
    admin
        .update_account_preferences(&alice, upload("a", "v1")?)
        .await?;
    let other = serde_json::to_value(admin.account_preferences(&bob).await?)?;
    assert_eq!(
        other,
        json!({
            "owner": "a:image", "theme": null, "palette": null, "locale": null,
            "number_scale": null, "experimental": null, "background": null, "custom": null
        })
    );
    assert!(admin.account_background(&bob).await?.is_none());
    assert!(matches!(
        admin
            .update_account_preferences(&bob, upload("a", "v2")?)
            .await,
        Err(PreferenceError::Owner)
    ));
    for reserved in [key(&alice), format!("{}:image", key(&alice))] {
        assert!(admin.get_setting(&reserved).await.is_err());
        assert!(admin.set_setting(&reserved, "override").await.is_err());
    }
    alice.username = Some("renamed".into());
    alice.session_id = "other-device".into();
    let data = serde_json::to_value(admin.account_preferences(&alice).await?)?;
    assert_eq!(data["theme"], "dark");
    assert_eq!(
        data["custom"],
        json!({"revision":"v1", "name":"", "position":-100, "highlight":100})
    );
    assert_eq!(
        admin.account_background(&alice).await?.unwrap().revision,
        "v1"
    );
    gw.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn revision_conflicts_are_atomic_and_adjustments_preserve_image() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gw = gateway(dir.path()).await?;
    let admin = gw.admin();
    let user = principal("a");
    admin
        .update_account_preferences(&user, upload("a", "v1")?)
        .await?;
    let initial = admin.account_background(&user).await?.unwrap();
    let apply = |fields: Value| {
        let mut fields = fields;
        fields["owner"] = json!("a");
        admin.update_account_preferences(&user, serde_json::from_value(fields).unwrap())
    };
    let adjust = |revision: &str| {
        apply(json!({
            "custom": {"previous":"v1", "value": {
                "revision":revision, "name":"new", "position":100, "highlight":0
            }}
        }))
    };
    let (first, second) = tokio::join!(adjust("v2"), adjust("v3"));
    let revision = match (first, second) {
        (Ok(()), Err(PreferenceError::Conflict)) => "v2",
        (Err(PreferenceError::Conflict), Ok(())) => "v3",
        result => panic!("expected one winner: {result:?}"),
    };
    let updated = admin.account_background(&user).await?.unwrap();
    assert_eq!(updated.revision, revision);
    assert_eq!(updated.data, initial.data);
    let stale = apply(json!({"theme":"light", "custom":{"previous":"v1", "value":null}})).await;
    assert!(matches!(stale, Err(PreferenceError::Conflict)));
    apply(json!({"number_scale":"chinese"})).await?;
    apply(json!({"background":"winter", "experimental":false})).await?;
    apply(json!({"custom":{"previous":revision, "value":null}})).await?;
    let data = serde_json::to_value(admin.account_preferences(&user).await?)?;
    assert_eq!(data["theme"], "dark");
    assert_eq!(data["experimental"], false);
    assert_eq!(data["number_scale"], "chinese");
    assert_eq!(data["background"], "winter");
    assert!(data["custom"].is_null());
    assert!(
        gw.storage
            .settings()
            .get(&format!("{}:image", key(&user)))
            .await?
            .is_none()
    );
    admin
        .update_account_preferences(&user, upload("a", "v4")?)
        .await?;
    apply(json!({"custom":{"previous":"v4", "value":null}})).await?;
    let data = serde_json::to_value(admin.account_preferences(&user).await?)?;
    assert_eq!(data["background"], "none");
    gw.shutdown().await;
    Ok(())
}

async fn concurrent_theme(
    first: &dyn stravia_core::storage::traits::SettingsStore,
    second: &dyn stravia_core::storage::traits::SettingsStore,
) -> anyhow::Result<()> {
    let key = key(&principal("race"));
    let patch = |theme| serde_json::from_value(json!({"owner":"race","theme":theme}));
    let (left, right) = tokio::try_join!(first.get(&key), second.get(&key))?;
    let (dark, light) = tokio::join!(
        commit_preferences(first, &key, left, patch("dark")?),
        commit_preferences(second, &key, right, patch("light")?)
    );
    let winner = match (dark, light) {
        (Ok(()), Err(PreferenceError::Conflict)) => "dark",
        (Err(PreferenceError::Conflict), Ok(())) => "light",
        other => panic!("unexpected CAS results: {other:?}"),
    };
    let saved = first.get(&key).await?.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&saved)?["preferences"]["theme"],
        winner
    );
    assert_eq!(second.get(&key).await?, Some(saved));
    Ok(())
}
#[tokio::test]
async fn sqlite_concurrent_theme_reports_conflict() -> anyhow::Result<()> {
    use stravia_core::storage::{SqliteStorage, WorkerStorage};
    let dir = tempfile::tempdir()?;
    let pool = stravia_core::test_support::migrated_sqlite_file_pool(dir.path()).await?;
    let second = sqlx::SqlitePool::connect_with((*pool.connect_options()).clone()).await?;
    concurrent_theme(
        SqliteStorage::from_pool(pool).settings(),
        SqliteStorage::from_pool(second).settings(),
    )
    .await
}
#[tokio::test]
#[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test PostgreSQL"]
async fn postgres_rejected_preference_write_preserves_both_keys() -> anyhow::Result<()> {
    use stravia_core::storage::{PostgresStorage, WorkerStorage, sql::config::SqlBackendConfig};
    use stravia_core::test_support::IsolatedPostgresSchema;

    let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")?;
    let isolated = IsolatedPostgresSchema::connect_latest(&url, "account_preferences", 2).await?;
    let result = async {
        let config = SqlBackendConfig::with_url(isolated.isolated_url()?);
        let storage = PostgresStorage::connect(config).await?;
        let schema: String = sqlx::query_scalar("SELECT current_schema()")
            .fetch_one(storage.pool())
            .await?;
        anyhow::ensure!(schema == isolated.schema());
        let store = storage.settings();
        let key = key(&principal("postgres"));
        let peer =
            PostgresStorage::connect(SqlBackendConfig::with_url(isolated.isolated_url()?)).await?;
        concurrent_theme(storage.settings(), peer.settings()).await?;
        peer.pool().close().await;
        let image = format!("{key}:image");
        let create = Some((image.as_str(), Some("raster")));
        let remove = Some((image.as_str(), None));
        assert!(store.compare_and_set(&key, None, "first", create).await?);
        assert!(!store.compare_and_set(&key, None, "second", remove).await?);
        assert!(
            !store
                .compare_and_set(&key, Some("old"), "second", remove)
                .await?
        );
        assert_eq!(store.get(&key).await?.as_deref(), Some("first"));
        assert_eq!(store.get(&image).await?.as_deref(), Some("raster"));
        assert!(
            store
                .compare_and_set(&key, Some("first"), "second", remove)
                .await?
        );
        assert_eq!(store.get(&key).await?.as_deref(), Some("second"));
        assert!(store.get(&image).await?.is_none());
        storage.pool().close().await;
        Ok(())
    }
    .await;
    isolated.close().await?;
    result
}

#[tokio::test]
async fn invalid_values_cannot_publish_partial_preferences() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gw = gateway(dir.path()).await?;
    let admin = gw.admin();
    let user = principal("a");
    for bad in [
        json!({"theme":null}),
        json!({"palette":"gray"}),
        json!({"locale":"en"}),
        json!({"number_scale":"zh-CN"}),
        json!({"number_scale":null}),
        json!({"experimental":1}),
        json!({"extra":true}),
        json!({"custom":null}),
        json!({"custom":{"previous":null}}),
        json!({"custom":{"value":null}}),
        json!({"custom":{"previous":null,"value":{"revision":"x","name":"", "position":0.5,"highlight":0}}}),
    ] {
        let mut input = bad;
        input["owner"] = json!("a");
        assert!(serde_json::from_value::<PreferenceUpdate>(input).is_err());
    }
    for (width, height) in [(12_001, 1), (1, 12_001)] {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(width, height)
            .write_to(&mut bytes, image::ImageFormat::Png)?;
        let mut patch = upload("a", "oversize")?;
        let value = patch.custom.as_mut().unwrap().value.as_mut().unwrap();
        value.image.as_mut().unwrap().data = STANDARD.encode(bytes.into_inner());
        assert!(matches!(
            admin.update_account_preferences(&user, patch).await,
            Err(PreferenceError::Invalid(_))
        ));
    }
    let corruptions: &[fn(&mut CustomValue)] = &[
        |v| v.metadata.position = -101,
        |v| v.metadata.highlight = 101,
        |v| v.metadata.name = "x".repeat(1025),
        |v| v.metadata.revision.clear(),
        |v| v.image = None,
        |v| v.image.as_mut().unwrap().mime = "image/jpeg".into(),
        |v| v.image.as_mut().unwrap().mime = "image/svg+xml".into(),
        |v| v.image.as_mut().unwrap().data = "not base64".into(),
        |v| v.image.as_mut().unwrap().data = "AAAA".repeat(MAX_IMAGE_BYTES.div_ceil(3)),
    ];
    for corrupt in corruptions {
        let mut patch = upload("a", "v1")?;
        corrupt(patch.custom.as_mut().unwrap().value.as_mut().unwrap());
        assert!(matches!(
            admin.update_account_preferences(&user, patch).await,
            Err(PreferenceError::Invalid(_))
        ));
    }
    assert!(gw.storage.settings().get(&key(&user)).await?.is_none());
    gw.shutdown().await;
    Ok(())
}
