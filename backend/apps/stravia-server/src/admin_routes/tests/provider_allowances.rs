use super::*;

#[tokio::test]
async fn provider_allowance_routes_share_the_core_contract() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let app = create_unprotected_router(gateway);

    let response = app
        .clone()
        .oneshot(Request::get("/api/v1/provider-allowances").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(json, serde_json::json!({ "data": {"items":[],"total":0} }));

    for request in [
        Request::get("/api/v1/provider-allowances/missing").body(Body::empty())?,
        Request::post("/api/v1/provider-allowances/missing/refresh").body(Body::empty())?,
    ] {
        let missing = app.clone().oneshot(request).await?;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body = to_bytes(missing.into_body(), usize::MAX).await?;
        let json: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(json["message"], "provider allowance is unavailable");
        assert_eq!(json["code"], "PROVIDER_ALLOWANCE_UNAVAILABLE");
    }
    Ok(())
}

#[tokio::test]
async fn provider_allowance_reset_requires_admin_and_complete_request() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (_gateway, app, token) = contents_fixture(directory.path()).await?;
    let path = "/api/v1/provider-allowances/missing/reset";

    let denied = app
        .clone()
        .oneshot(
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"grant_id":"grant","request_id":"00000000-0000-4000-8000-000000000000"}"#,
                ))?,
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    let unknown=app.clone().oneshot(Request::post(path).header("authorization",format!("Bearer {token}")).header("content-type","application/json").body(Body::from(r#"{"grant_id":"grant","request_id":"00000000-0000-4000-8000-000000000000","retry":true}"#))?).await?;
    assert_eq!(unknown.status(), StatusCode::CONFLICT);
    let result: serde_json::Value =
        serde_json::from_slice(&to_bytes(unknown.into_body(), usize::MAX).await?)?;
    assert_eq!(result["commit_state"], "unknown");
    assert_eq!(result["retryable"], false);
    assert_eq!(result["code"], "PROVIDER_ALLOWANCE_RESET_UNKNOWN_REQUEST");
    let incomplete = app
        .oneshot(
            Request::post(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"grant_id":"grant"}"#))?,
        )
        .await?;
    assert_eq!(incomplete.status(), StatusCode::UNPROCESSABLE_ENTITY);
    Ok(())
}

#[tokio::test]
async fn model_allowance_summaries_require_an_available_unsuspended_model() -> anyhow::Result<()> {
    use stravia_core::provider_models::{
        NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
        ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
    };
    let directory = tempfile::tempdir()?;
    let gateway = memory_gateway(directory.path()).await?;
    let now = chrono::Utc::now();
    let until_ms = now.timestamp_millis() + 3_600_000;
    let mut expected = Vec::new();
    for (name, healthy, expired, summary) in [
        ("partial", true, false, serde_json::json!("partial")),
        ("all", false, false, serde_json::json!("all")),
        ("expired", true, true, serde_json::Value::Null),
    ] {
        let provider = model_allowance_provider(&gateway, name).await?;
        for (id, presence, policy, status) in [
            (
                "blocked",
                ProviderModelPresence::Present,
                ProviderModelSelectionPolicy::Auto,
                None,
            ),
            (
                "missing",
                ProviderModelPresence::Missing,
                ProviderModelSelectionPolicy::Auto,
                None,
            ),
            (
                "disabled",
                ProviderModelPresence::Present,
                ProviderModelSelectionPolicy::ForceDisabled,
                None,
            ),
            (
                "deprecated",
                ProviderModelPresence::Present,
                ProviderModelSelectionPolicy::Auto,
                Some("deprecated"),
            ),
        ]
        .into_iter()
        .chain(healthy.then_some((
            "healthy",
            ProviderModelPresence::Present,
            ProviderModelSelectionPolicy::Auto,
            None,
        ))) {
            gateway
                .storage
                .provider_models()
                .create(
                    NewProviderModelRecord {
                        provider_id: provider.id.clone(),
                        model_id: id.into(),
                        source_kind: ProviderModelSourceKind::Discovered,
                        snapshot_state: SnapshotState::Unregistered,
                        source_metadata: None,
                        metadata_source_provider_id: None,
                        presence,
                        selection_policy: policy,
                        metadata: ProviderModelMetadata {
                            status: status.map(str::to_owned),
                            ..ProviderModelMetadata::bare(id)
                        },
                    },
                    None,
                )
                .await?;
        }
        gateway
            .storage
            .providers()
            .record_model_allowance_suspension(
                &provider.id,
                "blocked",
                now.timestamp_micros(),
                if expired {
                    now.timestamp_millis() - 1
                } else {
                    until_ms
                },
            )
            .await?;
        expected.push((provider.id, expired, summary));
    }
    let empty = model_allowance_provider(&gateway, "empty").await?;
    expected.push((empty.id, true, serde_json::Value::Null));
    let app = create_unprotected_router(gateway);
    let response = app
        .clone()
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let list: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    for (id, expired, summary) in expected {
        let listed = list["data"]["items"]
            .as_array()
            .expect("provider list")
            .iter()
            .find(|provider| provider["id"] == id)
            .expect("listed provider");
        assert_eq!(listed["model_allowance_suspension"], summary);
        let detail = app
            .clone()
            .oneshot(Request::get(format!("/api/v1/providers/{id}")).body(Body::empty())?)
            .await?;
        assert_eq!(detail.status(), StatusCode::OK);
        let detail: serde_json::Value =
            serde_json::from_slice(&to_bytes(detail.into_body(), usize::MAX).await?)?;
        assert_eq!(detail["data"]["model_allowance_suspension"], summary);
        let models = app
            .clone()
            .oneshot(Request::get(format!("/api/v1/providers/{id}/models")).body(Body::empty())?)
            .await?;
        assert_eq!(models.status(), StatusCode::OK);
        let models: serde_json::Value =
            serde_json::from_slice(&to_bytes(models.into_body(), usize::MAX).await?)?;
        assert_eq!(
            models["data"]["allowance_suspensions"],
            if expired {
                serde_json::json!({})
            } else {
                serde_json::json!({"blocked": until_ms})
            }
        );
        if let Some(blocked) = models["data"]["items"]
            .as_array()
            .expect("model list")
            .iter()
            .find(|model| model["id"] == "blocked")
        {
            assert_eq!(
                blocked["available"], true,
                "suspension must not rewrite inventory availability"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn model_allowance_resume_is_exact_and_preserves_newer_evidence_and_other_gates()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = memory_gateway(directory.path()).await?;
    let provider = model_allowance_provider(&gateway, "resume-models").await?;
    let now = chrono::Utc::now();
    let until_ms = now.timestamp_millis() + 3_600_000;
    for (id, observed_at) in [
        ("team/model+V1", now.timestamp_micros() - 1),
        ("model+v1", now.timestamp_micros() - 1),
        ("later", now.timestamp_micros() + 3_600_000_000),
    ] {
        gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                id,
                stravia_core::provider_models::CreateManualProviderModel {
                    template_id: None,
                    metadata: serde_json::json!({"name": id}),
                },
            )
            .await?;
        gateway
            .storage
            .providers()
            .record_model_allowance_suspension(&provider.id, id, observed_at, until_ms)
            .await?;
    }
    let providers = gateway.storage.providers();
    let current = providers.get(&provider.id).await?.expect("provider");
    let expected_version = ProviderCredentialVersion {
        provider_revision: current.revision,
        oauth_status_version: None,
    };
    let guards = vec!["credits".to_owned()];
    providers
        .replace_guarded_allowance_keys(&provider.id, &guards)
        .await?;
    let guard_state = AllowanceSuspensionState {
        suspended: true,
        suspended_at: Some(now.to_rfc3339()),
        triggered_keys: guards.clone(),
        earliest_reset_at: None,
        evidence_completed_at: now.timestamp_micros(),
    };
    assert!(
        providers
            .write_allowance_suspension(&provider.id, expected_version, &guard_state, &guards)
            .await?
    );
    assert!(
        providers
            .mark_credential_invalid(&provider.id, expected_version)
            .await?
    );
    let current = providers.get(&provider.id).await?.expect("provider");
    assert!(
        providers
            .record_account_hold(
                &provider.id,
                &ProviderAccountHoldEvidence {
                    provider_revision: current.revision,
                    oauth_connection_id: None,
                    started_at_micros: now.timestamp_micros(),
                    reason: AccountHoldReason::VerificationRequired,
                    source_operation: "infer".into(),
                    account_label: None,
                    action_url: None,
                    learn_more_url: None,
                }
            )
            .await?
    );
    let hold_before = providers.account_hold(&provider.id).await?;
    let provider_before = serde_json::to_value(providers.get(&provider.id).await?)?;
    let app = create_unprotected_router(gateway.clone());
    let path = format!(
        "/api/v1/providers/{}/model-allowance-suspension",
        provider.id
    );
    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(
                Request::delete(format!("{path}?model_id=team%2Fmodel%2BV1")).body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(to_bytes(response.into_body(), usize::MAX).await?.is_empty());
    }
    let remaining = providers.model_allowance_suspensions().await?;
    assert!(!remaining[&provider.id].contains_key("team/model+V1"));
    assert_eq!(
        remaining[&provider.id]["model+v1"], until_ms,
        "no segment/case normalization"
    );
    let response = app
        .clone()
        .oneshot(Request::delete(&path).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(providers.model_allowance_suspensions().await?, remaining);
    let response = app
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{}/models/actions/unpause-all",
                provider.id
            ))
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let remaining = providers.model_allowance_suspensions().await?;
    assert_eq!(
        remaining[&provider.id],
        std::collections::HashMap::from([("later".into(), until_ms)])
    );
    assert_eq!(
        providers.allowance_suspension(&provider.id).await?,
        Some(guard_state)
    );
    assert_eq!(
        providers.guarded_allowance_keys(&provider.id).await?,
        guards
    );
    assert_eq!(providers.account_hold(&provider.id).await?, hold_before);
    assert_eq!(
        serde_json::to_value(providers.get(&provider.id).await?)?,
        provider_before
    );
    Ok(())
}

#[tokio::test]
async fn model_allowance_resume_requires_admin_and_reports_missing_provider() -> anyhow::Result<()>
{
    let directory = tempfile::tempdir()?;
    let (_gateway, app, token) = contents_fixture(directory.path()).await?;
    let path = "/api/v1/providers/missing/model-allowance-suspension?model_id=x";
    let denied = app
        .clone()
        .oneshot(Request::delete(path).body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let missing = app
        .oneshot(
            Request::delete(path)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn provider_account_hold_routes_expose_hold_and_support_manual_reset() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = gateway
        .storage
        .providers()
        .create(stravia_core::db::models::CreateProviderRecord {
            name: "held-provider".into(),
            vendor: Some("antigravity".into()),
            protocol: "google-gemini".into(),
            base_url: "https://cloudcode-pa.googleapis.com".into(),
            preset_key: Some("antigravity".into()),
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: "sk-test".into(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    let recorded = gateway
        .storage
        .providers()
        .record_account_hold(
            &provider.id,
            &stravia_core::db::models::ProviderAccountHoldEvidence {
                provider_revision: provider.revision,
                oauth_connection_id: None,
                started_at_micros: chrono::Utc::now().timestamp_micros(),
                reason: stravia_core::db::models::AccountHoldReason::VerificationRequired,
                source_operation: "infer".into(),
                account_label: Some("user@example.com".into()),
                action_url: Some("https://accounts.google.com/signin/continue?plt=abc".into()),
                learn_more_url: Some("https://support.google.com/accounts/answer/40039".into()),
            },
        )
        .await?;
    assert!(recorded);

    let app = create_unprotected_router(gateway);

    // GET /api/v1/providers exposes account_hold
    let list_resp = app
        .clone()
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(list_resp.into_body(), usize::MAX).await?)?;
    assert_eq!(
        list_json["data"]["items"][0]["account_hold"]["reason"],
        "verification_required"
    );
    assert_eq!(
        list_json["data"]["items"][0]["account_hold"]["action_url"],
        "https://accounts.google.com/signin/continue?plt=abc"
    );

    // No current proof: never expose stored URLs or interpret even a forced body as a reset.
    let links = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{}/account-hold/links",
                provider.id
            ))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"force":true}"#))?,
        )
        .await?;
    assert_eq!(links.status(), StatusCode::OK);
    let links: serde_json::Value =
        serde_json::from_slice(&to_bytes(links.into_body(), usize::MAX).await?)?;
    assert_eq!(links["data"], serde_json::json!({}));
    let missing = app
        .clone()
        .oneshot(
            Request::post("/api/v1/providers/missing-id/account-hold/links").body(Body::empty())?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // POST /api/v1/providers/{id}/account-hold/resume with force=true clears hold
    let resume_resp = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{}/account-hold/resume",
                provider.id
            ))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"force":true}"#))?,
        )
        .await?;
    assert_eq!(resume_resp.status(), StatusCode::OK);
    let resume_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(resume_resp.into_body(), usize::MAX).await?)?;
    assert_eq!(resume_json["data"]["status"], "resumed");
    assert_eq!(resume_json["data"]["forced"], true);

    // Subsequent GET /api/v1/providers shows account_hold = null
    let after_resp = app
        .clone()
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    let after_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(after_resp.into_body(), usize::MAX).await?)?;
    assert!(after_json["data"]["items"][0]["account_hold"].is_null());

    // Unknown provider returns 404
    let missing_resp = app
        .oneshot(
            Request::post("/api/v1/providers/missing-id/account-hold/resume")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"force":true}"#))?,
        )
        .await?;
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    Ok(())
}
