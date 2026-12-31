use super::*;
use crate::GatewayAdminExt;

async fn antigravity_independent_image_recovery_case(
    retry_budget: i32,
    token_status: &'static str,
    retry_image_failure: bool,
) -> anyhow::Result<()> {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let succeeds = retry_budget > 0 && token_status == "200 OK";
    let request_count = if retry_budget == 0 {
        1
    } else if succeeds {
        3 + usize::from(retry_image_failure)
    } else {
        2
    };
    let refreshed_image_calls = std::sync::atomic::AtomicUsize::new(0);
    let server = local_tls_server(request_count, move |request| {
        if request.path == "/token" {
            return LocalResponse {
                status: token_status,
                ..LocalResponse::json(if token_status == "200 OK" {
                    json!({"access_token": "synthetic-new-access", "expires_in": 3600})
                } else {
                    json!({"error": "temporarily_unavailable"})
                })
            };
        }
        if request.headers.get("authorization").map(String::as_str)
            != Some("Bearer synthetic-new-access")
        {
            return LocalResponse {
                status: "401 Unauthorized",
                ..LocalResponse::json(json!({"error": {
                    "code": 401, "status": "UNAUTHENTICATED",
                    "message": "synthetic expired access token"
                }}))
            };
        }
        if retry_image_failure
            && refreshed_image_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
        {
            return LocalResponse {
                status: "503 Service Unavailable",
                ..LocalResponse::json(json!({"error": {
                    "code": 503, "status": "UNAVAILABLE",
                    "message": "synthetic transient image failure"
                }}))
            };
        }
        let event = json!({"response": {"candidates": [{
            "content": {"parts": [{"inlineData": {"mimeType": "image/png", "data": PNG}}]},
            "finishReason": "STOP"
        }]}});
        LocalResponse::json(event)
    })
    .await?;
    // The real capability send boundary authorizes an API-key principal.
    // Unlike the auxiliary-only fixtures, this consumer needs a SQL-backed
    // API-key store; keep its database isolated from every other fixture.
    let storage_directory = tempfile::tempdir()?;
    let pool =
        stravia_core::test_support::migrated_sqlite_file_pool(storage_directory.path()).await?;
    let storage = Arc::new(stravia_core::storage::SqliteStorage::from_pool(pool));
    let (_directory, gateway) = gateway_for_storage(&server, &["antigravity"], storage).await?;
    // Leave time running while SQLx performs real filesystem I/O; the
    // consumer uses a fresh credential and finishes before background refresh.
    tokio::task::yield_now().await;
    let provider =
        with_real_time_limit(synthetic_oauth_provider(&gateway, "antigravity", false)).await??;
    let original = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("original image credential")?;
    let model = "gemini-3.1-flash-image";
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            model,
            stravia_core::provider_models::CreateManualProviderModel {
                metadata: json!({
                    "id": model, "name": model, "capabilities": ["media_image"],
                    "modalities": {"input": ["text"], "output": ["image"]}
                }),
                template_id: None,
            },
        )
        .await?;
    let route = gateway
        .admin()
        .create_model(stravia_core::db::models::CreateRoute {
            model_id: "synthetic-oauth-image".into(),
            display_name: None,
            purpose: stravia_core::db::models::RoutePurpose::ImageGeneration,
            balance: Some("latency_preference".into()),
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: model.into(),
                enabled: true,
                priority: Some(0),
                first_token_timeout_ms: None,
                target_retry_budget: Some(retry_budget),
                target_cooldown_ms: Some(0),
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    let key = gateway
        .admin()
        .create_api_key(stravia_core::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "synthetic image owner".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
            spend_reset_policy: None,
        })
        .await?;
    // Exercise the real independent-capability consumer and installed Wasm
    // component, including HTTP Auth refresh, rather than a refresh-function mock.
    let result = with_real_time_limit(gateway.execute_vendor_route(
        &stravia_runtime_contract::Principal::new(key.id),
        &route,
        stravia_core::plugin::VendorRequest::MediaImage(stravia_vendor_sdk::MediaImageRequest {
            prompt: "synthetic loopback image".into(),
            references: Vec::new(),
            aspect_ratio: None,
            resolution: None,
            background: None,
        }),
        stravia_core::plugin::VendorCallContext::new(
            stravia_runtime_contract::CancellationToken::new(),
            stravia_runtime_contract::Deadline::fixed(
                std::time::Instant::now() + Duration::from_secs(30),
            ),
        ),
    ))
    .await?;
    if succeeds {
        let execution = result?;
        let stravia_vendor_sdk::OperationOutput::MediaImage(output) = execution.output else {
            anyhow::bail!("image consumer returned a different capability");
        };
        assert_eq!(output.artifacts.len(), 1);
        assert_eq!(
            output.artifacts[0].bytes,
            base64::engine::general_purpose::STANDARD.decode(PNG)?
        );
    } else {
        let error = result.err().context("image request must fail")?;
        if retry_budget == 0 {
            assert!(stravia_core::plugin::execution::is_credential_rejection(
                &error
            ));
        } else {
            assert!(!stravia_core::plugin::execution::is_credential_rejection(
                &error
            ));
            assert_eq!(
                error
                    .downcast_ref::<stravia_vendor_runtime::RuntimeError>()
                    .and_then(stravia_vendor_runtime::RuntimeError::upstream_status),
                Some(503),
            );
        }
    }
    assert_eq!(
        gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid(),
        retry_budget == 0,
    );
    let current = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("image credential retained")?;
    assert_eq!(current.connection_id, original.connection_id);
    assert_eq!(
        current.access_token,
        if succeeds {
            "synthetic-new-access"
        } else {
            "synthetic-old-access"
        },
    );
    assert_eq!(current.refresh_token.as_deref(), Some("synthetic-refresh"));
    let observed = with_real_time_limit(server.task).await???;
    assert_eq!(observed.len(), request_count);
    let refreshes: Vec<_> = observed
        .iter()
        .filter(|request| request.path == "/token")
        .collect();
    assert_eq!(refreshes.len(), usize::from(retry_budget > 0));
    for request in refreshes {
        assert_eq!(request.method, "POST");
        let form: BTreeMap<_, _> = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .collect();
        assert!(
            !form.contains_key("scope"),
            "legacy grants keep their scope"
        );
        assert_eq!(request.headers["user-agent"], "Go-http-client/1.1");
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            form.get("refresh_token").map(String::as_str),
            Some("synthetic-refresh")
        );
    }
    let images: Vec<_> = observed
        .iter()
        .filter(|request| request.path != "/token")
        .collect();
    assert_eq!(
        images.len(),
        if succeeds {
            2 + usize::from(retry_image_failure)
        } else {
            1
        },
    );
    for (index, request) in images.iter().enumerate() {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1internal:generateContent");
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some(if index == 0 {
                "Bearer synthetic-old-access"
            } else {
                "Bearer synthetic-new-access"
            }),
        );
        let body: Value = serde_json::from_slice(&request.body)?;
        assert_eq!(body["model"], model);
        assert_eq!(body["project"], "synthetic-project");
    }
    Ok(())
}

#[tokio::test]
async fn antigravity_independent_image_401_refreshes_with_target_budget() -> anyhow::Result<()> {
    antigravity_independent_image_recovery_case(1, "200 OK", false).await
}

#[tokio::test]
async fn antigravity_independent_image_retry_retains_refreshed_credential() -> anyhow::Result<()> {
    antigravity_independent_image_recovery_case(2, "200 OK", true).await
}

#[tokio::test]
async fn antigravity_independent_image_zero_budget_does_not_refresh() -> anyhow::Result<()> {
    antigravity_independent_image_recovery_case(0, "200 OK", false).await
}

#[tokio::test]
async fn antigravity_independent_image_transient_refresh_keeps_provider_valid() -> anyhow::Result<()>
{
    antigravity_independent_image_recovery_case(1, "503 Service Unavailable", false).await
}

#[tokio::test]
async fn antigravity_background_refresh_recovers_after_transient_token_endpoint_failure()
-> anyhow::Result<()> {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_calls = calls.clone();
    let server = local_tls_server(2, move |_| {
        if server_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            LocalResponse {
                status: "503 Service Unavailable",
                ..LocalResponse::json(json!({"error": "temporarily_unavailable"}))
            }
        } else {
            LocalResponse::json(json!({"access_token": "synthetic-new-access", "expires_in": 3600}))
        }
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["antigravity"]).await?;
    tokio::time::pause();
    // Drain the immediate background interval tick before publishing an expired
    // credential. The paused clock cannot reach the next 120-second tick while
    // the TLS exchanges are driven by with_real_time_limit.
    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    let provider =
        with_real_time_limit(synthetic_oauth_provider(&gateway, "antigravity", true)).await??;
    assert_eq!(
        with_real_time_limit(gateway.admin().refresh_oauth_providers()).await??,
        0
    );
    assert!(
        !gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid()
    );
    let retained = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("retained credential")?;
    assert_eq!(retained.refresh_token.as_deref(), Some("synthetic-refresh"));
    assert!(
        gateway
            .admin()
            .oauth_refresh()
            .is_in_backoff(&provider.id, &retained.connection_id)
    );
    assert_eq!(
        with_real_time_limit(gateway.admin().refresh_oauth_providers()).await??,
        0
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Backoff uses std::time::Instant, not the paused Tokio clock. Simulate expiry.
    gateway
        .admin()
        .oauth_refresh()
        .clear_backoff(&provider.id, &retained.connection_id);
    assert_eq!(
        with_real_time_limit(gateway.admin().refresh_oauth_providers()).await??,
        1
    );
    let credential = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("refreshed credential")?;
    assert_eq!(credential.access_token, "synthetic-new-access");
    assert_eq!(
        credential.refresh_token.as_deref(),
        Some("synthetic-refresh")
    );
    assert!(
        !gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid()
    );
    let observed = with_real_time_limit(server.task).await???;
    assert_eq!(observed.len(), 2);
    for request in observed {
        assert_eq!(request.path, "/token");
        assert_eq!(request.method, "POST");
        let form: BTreeMap<_, _> = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .collect();
        assert!(
            !form.contains_key("scope"),
            "legacy grants keep their scope"
        );
        assert_eq!(request.headers["user-agent"], "Go-http-client/1.1");
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            form.get("refresh_token").map(String::as_str),
            Some("synthetic-refresh")
        );
    }
    Ok(())
}

#[tokio::test]
async fn appeal_hold_survives_inflight_sample_link_queries_and_verified_credentials()
-> anyhow::Result<()> {
    use crate::provider_account_hold::ProviderAccountHoldResumeStatus;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use stravia_core::db::models::{ProviderAccountHoldEvidence, ProviderConnectionCheckResult};
    use stravia_vendor_sdk::AccountHoldReason;

    let release = Arc::new(Notify::new());
    let blocked = release.clone();
    let quota = AtomicUsize::new(0);
    let mut server = local_tls_server(12, move |request| {
        if request.path.ends_with(":fetchAvailableModels") {
            return LocalResponse::json(json!({"models": {}}));
        }
        if request.path.ends_with(":loadCodeAssist") {
            if quota.load(Ordering::SeqCst) == 5 {
                return LocalResponse {
                    status: "403 Forbidden",
                    ..LocalResponse::json(json!({"error":{"details":[
                        {"@type":"type.googleapis.com/google.rpc.ErrorInfo", "reason":"TOS_VIOLATION"},
                        {"@type":"type.googleapis.com/google.rpc.Help", "links":[{
                            "description":"Submit appeal", "url":"https://accounts.example.test/from-help"
                        }]}
                    ]}}))
                };
            }
            return if quota.load(Ordering::SeqCst) == 2 {
                LocalResponse::json(json!({"ineligibleTiers": [{"appealUrl": "https://accounts.example.test/new"}]}))
            } else {
                LocalResponse::json(json!({}))
            };
        }
        assert!(request.path.ends_with(":retrieveUserQuotaSummary"));
        let n = quota.fetch_add(1, Ordering::SeqCst);
        if n == 3 {
            return LocalResponse {
                status: "403 Forbidden",
                ..LocalResponse::json(json!({"error":{"details":[{
                    "@type":"type.googleapis.com/google.rpc.ErrorInfo", "reason":"VALIDATION_REQUIRED",
                    "metadata":{"validation_url":"https://accounts.example.test/wrong-kind"}
                }]}}))
            };
        }
        LocalResponse {
            release: (n == 0).then(|| blocked.clone()),
            ..LocalResponse::json(json!({"buckets":[{"bucketId":"window","window":"5h","remainingFraction":0.8}]}))
        }
    }).await?;
    let (_directory, gateway) = gateway_for(&server, &["antigravity"]).await?;
    let provider = synthetic_oauth_provider(&gateway, "antigravity", false).await?;
    let id = &provider.id;
    let admin = gateway.admin();
    let oauth = gateway
        .storage
        .oauth_credentials()
        .get(id)
        .await?
        .context("credential")?;
    let sample = admin.sample_provider_allowances_due();
    tokio::pin!(sample);
    tokio::select! {
        result = &mut sample => panic!("sample finished before release: {result:?}"),
        request = with_real_time_limit(server.requests.recv()) => {
            assert!(request?.context("quota request")?.path.ends_with(":retrieveUserQuotaSummary"));
        }
    }
    assert!(
        gateway
            .record_provider_account_hold(
                id,
                ProviderAccountHoldEvidence {
                    provider_revision: provider.revision,
                    oauth_connection_id: Some(oauth.connection_id),
                    started_at_micros: chrono::Utc::now().timestamp_micros(),
                    reason: AccountHoldReason::AppealRequired,
                    source_operation: "infer".into(),
                    account_label: None,
                    action_url: Some("https://antigravity.google.com/appeal".into()),
                    learn_more_url: Some("https://accounts.example.test/help".into()),
                }
            )
            .await
    );
    let original = admin
        .get_provider_account_hold(id)
        .await?
        .context("appeal hold")?;
    release.notify_one();
    with_real_time_limit(sample).await??;
    let cached = admin.get_provider_allowance(id).await?.context("sample")?;
    assert_eq!(cached.status, ProviderAllowanceStatus::Fresh);
    assert_eq!(cached.account_hold.as_ref(), Some(&original));
    admin.sample_provider_allowances_due().await?;
    for expected in [
        "https://accounts.example.test/new",
        // 额度可读但无链接、返回其他验证要求时，仍使用数据面记录的申诉地址。
        "https://antigravity.google.com/appeal",
        "https://antigravity.google.com/appeal",
        "https://accounts.example.test/from-help",
    ] {
        let links = admin
            .provider_account_hold_links(id)
            .await?
            .context("links")?;
        assert_eq!(links.action_url.as_deref(), Some(expected));
        assert_eq!(links.learn_more_url, original.learn_more_url);
        assert_eq!(
            admin.get_provider_account_hold(id).await?.as_ref(),
            Some(&original)
        );
        assert_eq!(
            admin.get_provider_allowance(id).await?.as_ref(),
            Some(&cached)
        );
    }
    let result = admin
        .resume_provider_account_hold(id, false)
        .await?
        .context("resume")?;
    assert_eq!(result.status, ProviderAccountHoldResumeStatus::StillHeld);
    assert!(result.account_hold.context("held")?.action_url.is_none());
    let check = admin.test_provider(id, Default::default()).await?;
    assert!(
        matches!(check, ProviderConnectionCheckResult::Passed { .. }),
        "{check:?}"
    );
    assert!(
        gateway
            .storage
            .providers()
            .account_held_provider_ids()
            .await?
            .contains(id)
    );
    let reset = admin
        .resume_provider_account_hold(id, true)
        .await?
        .context("reset")?;
    assert_eq!(reset.status, ProviderAccountHoldResumeStatus::Resumed);
    assert!(
        !gateway
            .storage
            .providers()
            .account_held_provider_ids()
            .await?
            .contains(id)
    );
    with_real_time_limit(server.task).await???;
    Ok(())
}

#[tokio::test]
async fn resume_account_hold_returns_only_current_allowance_links() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::provider_account_hold::ProviderAccountHoldResumeStatus;

    let requests = AtomicUsize::new(0);
    let server = local_tls_server(3, move |request| {
        assert!(request.path.ends_with(":retrieveUserQuotaSummary"));
        let mut response = match requests.fetch_add(1, Ordering::Relaxed) {
            0 => LocalResponse::json(json!({
                "error": {"details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "VALIDATION_REQUIRED",
                    "metadata": {
                        "validation_url": "https://accounts.google.com/verify?token=old",
                        "validation_learn_more_url": "https://support.google.com/old",
                    },
                }]},
            })),
            1 => {
                let mut response = LocalResponse::json(json!({"error": {"message": "timeout"}}));
                response.status = "504 Gateway Timeout";
                return response;
            }
            _ => LocalResponse::json(json!({
                "error": {"details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "VALIDATION_REQUIRED",
                    "metadata": {"validation_url": "https://accounts.google.com/verify?token=new"},
                }]},
            })),
        };
        response.status = "403 Forbidden";
        response
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["antigravity"]).await?;
    let provider = synthetic_oauth_provider(&gateway, "antigravity", false).await?;
    let admin = gateway.admin();

    with_real_time_limit(admin.refresh_provider_allowance(&provider.id))
        .await??
        .expect("Antigravity supports allowance");
    let initial_hold = admin
        .get_provider_account_hold(&provider.id)
        .await?
        .expect("verification holds the provider");
    assert_eq!(
        initial_hold.action_url.as_deref(),
        Some("https://accounts.google.com/verify?token=old")
    );
    assert_eq!(
        initial_hold.learn_more_url.as_deref(),
        Some("https://support.google.com/old")
    );

    let timed_out = with_real_time_limit(admin.resume_provider_account_hold(&provider.id, false))
        .await??
        .expect("provider exists");
    assert_eq!(timed_out.status, ProviderAccountHoldResumeStatus::StillHeld);
    assert_eq!(timed_out.probe.as_deref(), Some("allowance"));
    let hold = timed_out.account_hold.expect("still held");
    assert_eq!(hold.action_url, None);
    assert_eq!(hold.learn_more_url, None);
    assert_eq!(
        admin.get_provider_account_hold(&provider.id).await?,
        Some(initial_hold)
    );

    let refreshed = with_real_time_limit(admin.resume_provider_account_hold(&provider.id, false))
        .await??
        .expect("provider exists");
    assert_eq!(refreshed.status, ProviderAccountHoldResumeStatus::StillHeld);
    let hold = refreshed.account_hold.expect("still held");
    assert_eq!(
        hold.action_url.as_deref(),
        Some("https://accounts.google.com/verify?token=new")
    );
    assert_eq!(
        hold.learn_more_url, None,
        "the probe did not return a help link"
    );
    let persisted = admin
        .get_provider_account_hold(&provider.id)
        .await?
        .expect("still held");
    assert_eq!(
        persisted.learn_more_url.as_deref(),
        Some("https://support.google.com/old"),
        "the response does not alter retained storage evidence"
    );
    with_real_time_limit(server.task).await???;

    gateway
        .storage
        .providers()
        .update(
            &provider.id,
            stravia_core::db::models::UpdateProvider {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    let disabled = admin
        .refresh_provider_allowance(&provider.id)
        .await?
        .expect("disabled provider still supports allowance");
    let hold = disabled.account_hold.expect("still held while disabled");
    assert_eq!(hold.action_url, None);
    assert_eq!(hold.learn_more_url, None);
    assert_eq!(
        admin.get_provider_account_hold(&provider.id).await?,
        Some(persisted)
    );
    Ok(())
}

#[tokio::test]
async fn antigravity_invalid_grant_pauses_background_refresh_until_explicit_reconnect()
-> anyhow::Result<()> {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_calls = calls.clone();
    let server = local_tls_server(2, move |_| {
        if server_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            LocalResponse {
                status: "400 Bad Request",
                ..LocalResponse::json(json!({"error": "invalid_grant"}))
            }
        } else {
            LocalResponse::json(json!({
                "access_token": "synthetic-reconnected-access",
                "refresh_token": "synthetic-reconnected-refresh",
                "expires_in": 3600
            }))
        }
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["antigravity"]).await?;
    tokio::time::pause();
    with_real_time_limit(async {
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        let provider = synthetic_oauth_provider(&gateway, "antigravity", true).await?;
        assert!(
            gateway
                .admin()
                .reconnect_provider_oauth(&provider.id)
                .await
                .is_err()
        );
        assert!(
            gateway
                .admin()
                .get_provider(&provider.id)
                .await?
                .credential_invalid()
        );
        assert_eq!(gateway.admin().refresh_oauth_providers().await?, 0);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        gateway
            .admin()
            .reconnect_provider_oauth(&provider.id)
            .await?;
        assert!(
            !gateway
                .admin()
                .get_provider(&provider.id)
                .await?
                .credential_invalid()
        );
        let credential = gateway
            .storage
            .oauth_credentials()
            .get(&provider.id)
            .await?
            .context("explicitly reconnected credential")?;
        assert_eq!(credential.access_token, "synthetic-reconnected-access");
        assert_eq!(
            credential.refresh_token.as_deref(),
            Some("synthetic-reconnected-refresh")
        );
        assert_eq!(server.task.await??.len(), 2);
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn google_ai_ultra_sync_enriches_modalities_efforts_limits_and_cost_from_google_catalog()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "antigravity").await?;

    let google_scope = serde_json::to_vec(&json!({
        "gemini-4-hydrogen": {
            "id": "gemini-4-hydrogen",
            "name": "Gemini 4 Hydrogen",
            "family": "gemini",
            "attachment": true,
            "reasoning": true,
            "tool_call": true,
            "reasoning_options": [{ "type": "effort", "values": ["low", "medium", "high", "xhigh"] }],
            "modalities": { "input": ["text", "image", "video", "audio", "pdf"], "output": ["text"] },
            "limit": { "context": 1048576, "output": 65536 },
            "cost": { "input": 1.5, "output": 7.5, "cache_read": 0.075 }
        },
        "gemini-4-neon": {
            "id": "gemini-4-neon",
            "name": "Gemini 4 Neon",
            "family": "gemini",
            "attachment": true,
            "reasoning": true,
            "tool_call": true,
            "reasoning_options": [{ "type": "effort", "values": ["low", "medium", "high", "xhigh"] }],
            "modalities": { "input": ["text", "image", "video", "audio", "pdf"], "output": ["text"] },
            "limit": { "context": 1048576, "output": 65536 },
            "cost": { "input": 3, "output": 15, "cache_read": 0.15 }
        },
        "gemini-4-carbon": {
            "id": "gemini-4-carbon",
            "name": "Gemini 4 Carbon",
            "family": "gemini",
            "attachment": true,
            "reasoning": true,
            "tool_call": true,
            "reasoning_options": [{ "type": "effort", "values": ["low", "medium", "high"] }],
            "modalities": { "input": ["text", "image", "video", "audio", "pdf"], "output": ["text"] },
            "limit": { "context": 1048576, "output": 32768 },
            "cost": { "input": 4, "output": 20, "cache_read": 0.2 }
        },
        "gemini-3.5-flash-lite": {
            "id": "gemini-3.5-flash-lite",
            "name": "Gemini 3.5 Flash Lite",
            "family": "gemini-flash-lite",
            "attachment": true,
            "reasoning": true,
            "tool_call": true,
            "reasoning_options": [{ "type": "effort", "values": ["minimal", "low", "medium", "high"] }],
            "modalities": { "input": ["text", "image", "video", "audio", "pdf"], "output": ["text"] },
            "limit": { "context": 1048576, "output": 65536 },
            "cost": { "input": 0.3, "output": 2.5, "cache_read": 0.03 }
        },
        "gemini-flash-lite-latest": {
            "id": "gemini-flash-lite-latest",
            "name": "Gemini Flash-Lite Latest",
            "family": "gemini-flash-lite",
            "attachment": true,
            "reasoning": true,
            "tool_call": true,
            "reasoning_options": [{ "type": "effort", "values": ["minimal", "low", "medium", "high"] }],
            "modalities": { "input": ["text", "image", "video", "audio", "pdf"], "output": ["text"] },
            "limit": { "context": 1048576, "output": 65536 },
            "cost": { "input": 0.3, "output": 2.5, "cache_read": 0.03 }
        }
    }))?;
    gateway
        .provider_catalog
        .install_provider_scope("google", &google_scope)
        .await?;

    let base_url = "https://generativelanguage.googleapis.com/v1beta";
    let session = gateway
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: "antigravity".into(),
                channel: "google-ai-ultra".into(),
                provider_id: None,
                base_url: base_url.into(),
                protocol: Some("google-interactions".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: "http://127.0.0.1:41923/oauth2callback".into(),
                listener_port: None,
                fallback_reason: None,
            },
        )
        .await?;
    let bundle = stravia_core::auth::CredentialBundle {
        access_token: Some("ultra-tok".into()),
        refresh_token: Some("ultra-refresh".into()),
        expires_at: Some("2099-01-01T00:00:00Z".into()),
        resource_url: Some(base_url.into()),
        raw: json!({}),
        ..Default::default()
    };
    let runtime = {
        let mut sessions = gateway.auth_sessions.write().await;
        let record = sessions
            .get_mut(&session.session_id)
            .context("synthetic ultra session")?;
        record.status = stravia_core::auth::AuthSessionStatus::Ready.as_str().into();
        record.result_json = Some(serde_json::to_string(&bundle)?);
        record.expires_at = bundle.expires_at.clone();
        record
            .vendor_runtime
            .clone()
            .context("synthetic ultra session runtime")?
    };
    let (_, operation, _) = gateway.vendor_plugins.acquire("antigravity")?;
    let publication = operation.publication_fence(
        runtime.cancellation.clone(),
        stravia_runtime_contract::Deadline::fixed(
            std::time::Instant::now() + Duration::from_secs(600),
        ),
    );
    drop(operation);
    *runtime.publication.lock().await = Some(publication);
    let provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &session.session_id,
            CreateProvider {
                name: Some("Google AI Ultra".to_owned()),
                source: ProviderSourceInput::Custom {
                    vendor: "antigravity".into(),
                    channel: "google-ai-ultra".into(),
                    protocol: Some("google-interactions".into()),
                    base_url: base_url.into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            },
        )
        .await?;

    let summary = gateway.admin().sync_provider_models(&provider.id).await?;
    assert_eq!(summary.added, 6);

    let neon = gateway
        .admin()
        .get_provider_model(&provider.id, "gemini-4-neon")
        .await?;
    assert_eq!(
        neon.snapshot_state,
        stravia_core::provider_models::SnapshotState::Imported {
            source: stravia_core::provider_models::SourceStamp::ProviderCatalog {
                provider_id: "google".to_owned(),
            },
            pinned: std::collections::BTreeSet::new(),
        }
    );
    let modalities = neon.metadata.modalities.as_ref().expect("neon modalities");
    assert_eq!(
        modalities.input,
        vec!["text", "image", "video", "audio", "pdf"]
    );
    assert_eq!(modalities.output, vec!["text"]);
    assert_eq!(
        neon.metadata.reasoning_efforts.as_deref(),
        Some(
            &[
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "xhigh".to_owned(),
            ][..]
        )
    );
    let limit = neon.metadata.limit.as_ref().expect("neon limit");
    assert_eq!(limit.context, Some(1_048_576));
    let cost = neon.metadata.cost.as_ref().expect("neon cost");
    assert_eq!(cost.prices.input, Some(rust_decimal::Decimal::new(3, 0)));
    assert_eq!(cost.prices.output, Some(rust_decimal::Decimal::new(15, 0)));
    assert_eq!(
        cost.prices.cache_read,
        Some(rust_decimal::Decimal::new(15, 2))
    );

    let carbon = gateway
        .admin()
        .get_provider_model(&provider.id, "gemini-4-carbon")
        .await?;
    assert_eq!(
        carbon.metadata.reasoning_efforts.as_deref(),
        Some(&["low".to_owned(), "medium".to_owned(), "high".to_owned()][..])
    );
    let carbon_cost = carbon.metadata.cost.as_ref().expect("carbon cost");
    assert_eq!(
        carbon_cost.prices.input,
        Some(rust_decimal::Decimal::new(4, 0))
    );
    assert_eq!(
        carbon_cost.prices.output,
        Some(rust_decimal::Decimal::new(20, 0))
    );

    let flash_lite = gateway
        .admin()
        .get_provider_model(&provider.id, "gemini-3.5-flash-lite")
        .await?;
    assert_eq!(
        flash_lite.metadata.reasoning_efforts.as_deref(),
        Some(
            &[
                "minimal".to_owned(),
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
            ][..]
        )
    );

    gateway.shutdown().await;
    Ok(())
}
