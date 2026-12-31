use super::*;
use stravia_core::provider_models::{
    ModelOperation, NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
    ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
};

use std::sync::Mutex;
use stravia_core::gateway::{
    AllowanceSuspensionObserver, GatewayExtension, GatewayExtensions, ModelRoutingHoldInfo,
    ModelRoutingHoldKind, ModelRoutingHoldProvider, ModelRoutingHolds,
};

type AllowanceChanges = Vec<(String, Option<String>)>;

#[derive(Default, Clone)]
struct ExtensionFixture {
    changes: Arc<Mutex<AllowanceChanges>>,
    holds: Arc<Mutex<ModelRoutingHolds>>,
}
impl ModelRoutingHoldProvider for ExtensionFixture {
    fn active_holds(&self) -> ModelRoutingHolds {
        self.holds.lock().unwrap().clone()
    }
}
impl AllowanceSuspensionObserver for ExtensionFixture {
    fn on_changed(&self, p: &str, m: Option<&str>) {
        self.changes
            .lock()
            .unwrap()
            .push((p.into(), m.map(str::to_owned)));
    }
}
#[async_trait::async_trait]
impl GatewayExtension for ExtensionFixture {
    async fn install(&self, _: &Gateway, ext: &mut GatewayExtensions) -> anyhow::Result<()> {
        ext.model_routing_hold_provider = Some(Arc::new(self.clone()));
        ext.allowance_suspension_observer = Some(Arc::new(self.clone()));
        Ok(())
    }
}
#[tokio::test]
async fn fingerprint_routing_hold_survives_allowance_clear() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let fixture = ExtensionFixture::default();
    let gw = Gateway::builder(GatewayConfig {
        data_dir: dir.path().into(),
        ..Default::default()
    })
    .storage(Arc::new(MemoryStorage::new(vec![], vec![], vec![])))
    .extension(Arc::new(fixture.clone()))
    .build()
    .await?;
    let p = model_allowance_provider(&gw, "held").await?.id;
    let key = (p.clone(), "org/model".to_owned());
    fixture.holds.lock().unwrap().insert(
        key.clone(),
        ModelRoutingHoldInfo {
            kind: ModelRoutingHoldKind::Temporary,
            reason: "review".into(),
            retry_at_unix_ms: None,
        },
    );
    gw.refresh_model_routing_holds();
    gw.admin()
        .clear_provider_model_allowance_suspensions(&p, Some(&key.1))
        .await?;
    assert_eq!(
        fixture.changes.lock().unwrap().as_slice(),
        &[(p.clone(), Some(key.1.clone()))]
    );
    assert!(gw.model_routing_holds().contains_key(&key));
    for (id, presence, selection_policy) in [
        (
            "org/model",
            ProviderModelPresence::Present,
            ProviderModelSelectionPolicy::Auto,
        ),
        (
            "disabled",
            ProviderModelPresence::Present,
            ProviderModelSelectionPolicy::ForceDisabled,
        ),
        (
            "missing",
            ProviderModelPresence::Missing,
            ProviderModelSelectionPolicy::Auto,
        ),
    ] {
        gw.storage()
            .provider_models()
            .create(
                NewProviderModelRecord {
                    provider_id: p.clone(),
                    model_id: id.into(),
                    source_kind: if presence == ProviderModelPresence::Missing {
                        ProviderModelSourceKind::Discovered
                    } else {
                        ProviderModelSourceKind::Manual
                    },
                    snapshot_state: SnapshotState::Unregistered,
                    source_metadata: None,
                    metadata_source_provider_id: None,
                    presence,
                    selection_policy,
                    metadata: ProviderModelMetadata::bare(id),
                },
                None,
            )
            .await?;
        fixture.holds.lock().unwrap().insert(
            (p.clone(), id.into()),
            gw.model_routing_holds()[&key].clone(),
        );
    }
    gw.refresh_model_routing_holds();
    let list = gw.admin().list_provider_models(&p).await?;
    assert_eq!(list.models.len(), 3);
    assert_eq!(list.model_routing_holds.len(), 1);
    assert!(list.model_routing_holds.contains_key(&key.1));
    fixture.changes.lock().unwrap().clear();
    gw.admin().delete_manual_provider_model(&p, &key.1).await?;
    assert!(
        gw.admin()
            .delete_manual_provider_model(&p, &key.1)
            .await
            .is_err()
    );
    gw.admin().delete_provider(&p).await?;
    assert_eq!(
        fixture.changes.lock().unwrap().as_slice(),
        &[(p.clone(), Some(key.1.clone())), (p, None)]
    );
    fixture.holds.lock().unwrap().clear();
    gw.refresh_model_routing_holds();
    assert!(gw.model_routing_holds().is_empty());
    Ok(())
}

#[tokio::test]
async fn fingerprint_requires_admin() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (_gateway, app, _) = contents_fixture(dir.path()).await?;
    for request in [
        Request::get("/api/v1/fingerprints/bank"),
        Request::post("/api/v1/providers/p/fingerprints/actions/probe"),
    ] {
        let denied = app.clone().oneshot(request.body(Body::empty())?).await?;
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }
    Ok(())
}
#[tokio::test]
async fn fingerprint_slash_model_revision_and_single_flight() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gw = memory_gateway(dir.path()).await?;
    let p = model_allowance_provider(&gw, "fingerprint").await?.id;
    let id = "org/model";
    gw.storage()
        .provider_models()
        .create(
            NewProviderModelRecord {
                provider_id: p.clone(),
                model_id: id.into(),
                source_kind: ProviderModelSourceKind::Manual,
                snapshot_state: SnapshotState::Unregistered,
                source_metadata: None,
                metadata_source_provider_id: None,
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                metadata: ProviderModelMetadata {
                    operations: vec![ModelOperation::Infer],
                    modalities: Some(stravia_core::provider_models::ModelModalities::text_only()),
                    ..ProviderModelMetadata::bare(id)
                },
            },
            None,
        )
        .await?;
    let app = create_unprotected_router(gw);
    let base = format!("/api/v1/providers/{p}/fingerprints");
    let request = |path: &str, method: &str, body: serde_json::Value| {
        Request::builder()
            .method(method)
            .uri(format!("{base}/{path}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
    };
    let update = serde_json::json!({"model_id":id,"target_mode":"auto","top_k":2,"min_confidence":0.1,"reasoning_effort":"low","revision":0});
    for expected in [StatusCode::OK, StatusCode::CONFLICT] {
        let result = app
            .clone()
            .oneshot(request("target", "PUT", update.clone())?)
            .await?;
        assert_eq!(result.status(), expected);
    }
    let invalid = app
        .clone()
        .oneshot(request(
            "actions/probe",
            "POST",
            serde_json::json!({"model_id":id,"unexpected":true}),
        )?)
        .await?;
    assert!(invalid.status().is_client_error());
    let start = || {
        app.clone()
            .oneshot(request("actions/probe", "POST", serde_json::json!({"model_id":id})).unwrap())
    };
    let (first, second) = tokio::join!(biased;start(),start());
    let first = first?;
    let second = second?;
    assert_eq!(first.status(), StatusCode::ACCEPTED);
    assert_eq!(second.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(first.into_body(), 8192).await?)?;
    assert!(body["data"]["active_probe"]["run_id"].is_string());
    let detail = app
        .clone()
        .oneshot(Request::get(format!("{base}/detail?model_id=org%2Fmodel")).body(Body::empty())?)
        .await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let list = app
        .oneshot(Request::get(format!("/api/v1/providers/{p}/models")).body(Body::empty())?)
        .await?;
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(list.into_body(), 1024 * 1024).await?)?;
    assert!(body["data"]["fingerprint_statuses"][id].is_object());
    assert!(body["data"].get("model_routing_holds").is_none());
    Ok(())
}
