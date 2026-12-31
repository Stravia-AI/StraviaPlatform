use super::*;
use crate::GatewayAdminExt;

#[tokio::test]
async fn codex_unsaved_connection_authorizes_and_checks_credentials() -> anyhow::Result<()> {
    let server = local_tls_server(2, |request| {
        LocalResponse::json(if request.path == "/oauth/token" {
            json!({
                "access_token": "synthetic-new-access",
                "refresh_token": "synthetic-refresh",
                "expires_in": 3600
            })
        } else {
            json!({"rate_limit": {}})
        })
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["openai-codex"]).await?;
    let redirect_uri = "http://localhost:1457/auth/callback";
    let session = gateway
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: "openai-codex".into(),
                channel: "codex".into(),
                provider_id: None,
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                protocol: None,
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: redirect_uri.into(),
                listener_port: None,
                fallback_reason: None,
            },
        )
        .await?;
    let auth_url = session
        .auth_url
        .as_deref()
        .context("Codex authorization URL")?;
    let state = query_parameter(auth_url, "state")?;
    let status = with_real_time_limit(gateway.admin().complete_oauth_session(
        &session.session_id,
        AuthCompletionInput {
            input: AuthCompletionValue::CallbackUrl {
                value: format!("{redirect_uri}?code=synthetic-code&state={state}"),
            },
        },
    ))
    .await??;
    assert!(matches!(status, AuthSessionStatusData::Ready { .. }));

    let check = with_real_time_limit(gateway.admin().test_provider(
        "draft",
        crate::ProviderConnectionCheckInput {
            configuration: Some(crate::ProviderConfigurationPreviewInput {
                provider_id: None,
                vendor_id: "openai-codex".into(),
                channel: "codex".into(),
                protocol: Some("open-responses".into()),
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                options: BTreeMap::new(),
                credentials: BTreeMap::new(),
            }),
            proxy_mode: Some("none".into()),
            authorization_id: Some(session.session_id),
        },
    ))
    .await??;
    assert!(
        matches!(
            check,
            stravia_core::db::models::ProviderConnectionCheckResult::Passed {
                verified: stravia_vendor_sdk::ConnectionCheckVerification::Credentials,
                ..
            }
        ),
        "{check:?}"
    );
    assert!(gateway.admin().list_providers().await?.is_empty());

    let observed = with_real_time_limit(server.task).await???;
    let usage = &observed[1];
    assert_eq!(usage.method, "GET");
    assert_eq!(usage.path, "/backend-api/wham/usage");
    assert_eq!(
        usage.headers.get("authorization").map(String::as_str),
        Some("Bearer synthetic-new-access")
    );
    assert!(!usage.headers.contains_key("cookie"));
    let exchange = &observed[0];
    assert_eq!(exchange.method, "POST");
    assert_eq!(exchange.path, "/oauth/token");
    assert_eq!(
        exchange.headers.get("host").map(String::as_str),
        Some("auth.openai.com")
    );
    assert!(!exchange.headers.contains_key("cookie"));
    let form: BTreeMap<_, _> = url::form_urlencoded::parse(&exchange.body)
        .into_owned()
        .collect();
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(form.get("code").map(String::as_str), Some("synthetic-code"));
    assert_eq!(
        form.get("redirect_uri").map(String::as_str),
        Some(redirect_uri)
    );
    let verifier = form.get("code_verifier").context("PKCE verifier")?;
    assert_eq!(
        query_parameter(auth_url, "code_challenge")?,
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()))
    );
    Ok(())
}

#[tokio::test]
async fn provider_device_identity_is_stable_and_isolated() -> anyhow::Result<()> {
    use stravia_runtime_contract::{CancellationToken, Deadline};
    use stravia_vendor_sdk::Operation;

    let server = local_tls_server(1, |_| LocalResponse::json(json!({"rate_limit": {}}))).await?;
    let vendor = "openai-codex";
    let (_directory, gateway) = gateway_for(&server, &[vendor]).await?;
    let first_provider = synthetic_oauth_provider(&gateway, vendor, false).await?;
    let context = stravia_core::plugin::VendorCallContext::new(
        CancellationToken::new(),
        Deadline::from_now(Duration::from_secs(30)),
    );
    let prepare =
        |id| gateway.prepare_vendor_execution(id, None, Operation::ConnectionCheck, &context);
    let first = prepare(&first_provider.id).await?.provider().clone();
    gateway
        .admin()
        .update_provider(
            &first_provider.id,
            stravia_core::db::models::UpdateProvider {
                name: Some("Renamed Codex Provider".into()),
                ..Default::default()
            },
        )
        .await?;
    let second = synthetic_oauth_connection(
        &gateway,
        vendor,
        "Codex copy",
        false,
        Some(&first_provider.id),
    )
    .await?;
    let before_copy = prepare(&second.id).await?.provider().clone();
    gateway.admin().publish_provider_bindings().await?;
    let second_execution = prepare(&second.id).await?;
    let repeat_execution = prepare(&first_provider.id).await?;
    let key = "client_installation_id";
    let id = &first.operation_metadata[key];
    let raw = id.as_str().context("missing virtual installation UUID")?;
    assert!(uuid::Uuid::parse_str(raw).is_ok());
    assert_ne!(raw, gateway.client_installation_id.as_ref());
    assert_ne!(id, &second_execution.provider().operation_metadata[key]);
    assert_eq!(
        before_copy.operation_metadata[key],
        second_execution.provider().operation_metadata[key]
    );
    assert_eq!(id, &repeat_execution.provider().operation_metadata[key]);

    let saved =
        gateway.create_vendor_session_scope(vendor, Some(&first_provider.id), first.clone())?;
    assert_eq!(id, &saved.provider.operation_metadata[key]);
    let draft_one = gateway.create_vendor_session_scope(vendor, None, first.clone())?;
    let draft_two = gateway.create_vendor_session_scope(vendor, None, first.clone())?;
    assert_ne!(id, &draft_one.provider.operation_metadata[key]);
    assert_ne!(
        draft_one.provider.operation_metadata[key],
        draft_two.provider.operation_metadata[key]
    );
    Ok(())
}

#[tokio::test]
async fn codex_edited_draft_checks_saved_credentials_without_updating_provider()
-> anyhow::Result<()> {
    let server = local_tls_server(1, |_| LocalResponse::json(json!({"rate_limit": {}}))).await?;
    let (_directory, gateway) = gateway_for(&server, &["openai-codex"]).await?;
    let provider = synthetic_oauth_provider(&gateway, "openai-codex", false).await?;
    let check = with_real_time_limit(gateway.admin().test_provider(
        &provider.id,
        crate::ProviderConnectionCheckInput {
            configuration: Some(crate::ProviderConfigurationPreviewInput {
                provider_id: Some(provider.id.clone()),
                vendor_id: "openai-codex".into(),
                channel: "codex".into(),
                protocol: Some("open-responses".into()),
                base_url: "https://chatgpt.com/backend-api/codex/edited".into(),
                options: BTreeMap::new(),
                credentials: BTreeMap::new(),
            }),
            proxy_mode: Some("none".into()),
            authorization_id: None,
        },
    ))
    .await??;
    assert!(
        matches!(
            check,
            stravia_core::db::models::ProviderConnectionCheckResult::Passed {
                verified: stravia_vendor_sdk::ConnectionCheckVerification::Credentials,
                ..
            }
        ),
        "{check:?}"
    );
    let stored = gateway.admin().get_provider(&provider.id).await?;
    assert_eq!(stored.base_url, provider.base_url);
    assert_eq!(stored.last_test_success, provider.last_test_success);
    assert_eq!(stored.last_test_at, provider.last_test_at);
    let observed = with_real_time_limit(server.task).await???;
    assert_eq!(observed[0].path, "/backend-api/wham/usage");
    assert_eq!(
        observed[0].headers.get("authorization").map(String::as_str),
        Some("Bearer synthetic-old-access")
    );
    Ok(())
}

async fn codex_auxiliary_refresh_case(
    discover: bool,
    expired: bool,
    token_status: &'static str,
    retried_status: &'static str,
) -> anyhow::Result<()> {
    let request_count = if expired || token_status != "200 OK" {
        2
    } else {
        3
    };
    let server = local_tls_server(request_count, move |request| {
        if request.path == "/oauth/token" {
            return LocalResponse {
                status: token_status,
                ..LocalResponse::json(if token_status == "200 OK" {
                    json!({"access_token": "synthetic-new-access",
                        "refresh_token": "synthetic-rotated-refresh", "expires_in": 3600})
                } else {
                    json!({"error": "temporarily_unavailable"})
                })
            };
        }
        let new_token = request.headers.get("authorization").map(String::as_str)
            == Some("Bearer synthetic-new-access");
        if !new_token || retried_status != "200 OK" {
            return LocalResponse {
                status: "401 Unauthorized",
                ..LocalResponse::json(json!({"error": {"message": "synthetic unauthorized"}}))
            };
        }
        LocalResponse::json(if discover {
            json!({"models": [{"slug": "synthetic-codex-model", "display_name": "Synthetic Codex model"}]})
        } else {
            json!({"rate_limit": {"primary_window": {
                "used_percent": 25, "limit_window_seconds": 18000
            }}})
        })
    }).await?;
    let (_directory, gateway) = gateway_for(&server, &["openai-codex"]).await?;
    let provider = synthetic_oauth_provider(&gateway, "openai-codex", expired).await?;
    let succeeds = token_status == "200 OK" && retried_status == "200 OK";
    if discover {
        let result =
            with_real_time_limit(gateway.admin().get_provider_models(&provider.id)).await?;
        if succeeds {
            assert_eq!(result?, vec!["synthetic-codex-model"]);
        } else {
            assert!(result.is_err());
        }
    } else {
        let snapshot =
            with_real_time_limit(gateway.admin().refresh_provider_allowance(&provider.id))
                .await??
                .context("Codex allowance snapshot")?;
        if succeeds {
            assert_eq!(snapshot.status, ProviderAllowanceStatus::Fresh);
            assert_eq!(snapshot.allowances.len(), 1);
        } else {
            assert_ne!(snapshot.status, ProviderAllowanceStatus::Fresh);
        }
    }
    assert_eq!(
        gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid(),
        token_status == "200 OK" && retried_status == "401 Unauthorized",
    );
    let credential = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("Codex credential retained")?;
    assert_eq!(
        credential.refresh_token.as_deref(),
        Some(if token_status == "200 OK" {
            "synthetic-rotated-refresh"
        } else {
            "synthetic-refresh"
        }),
    );
    let observed = with_real_time_limit(server.task).await???;
    let token_requests: Vec<_> = observed
        .iter()
        .filter(|request| request.path == "/oauth/token")
        .collect();
    assert_eq!(
        token_requests.len(),
        1,
        "one token exchange per auxiliary operation"
    );
    let form: BTreeMap<_, _> = url::form_urlencoded::parse(&token_requests[0].body)
        .into_owned()
        .collect();
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("refresh_token")
    );
    assert_eq!(
        form.get("refresh_token").map(String::as_str),
        Some("synthetic-refresh")
    );
    if expired {
        assert_eq!(
            observed[0].path, "/oauth/token",
            "refresh precedes the auxiliary HTTP request"
        );
    }
    let auxiliary: Vec<_> = observed
        .iter()
        .filter(|request| request.path != "/oauth/token")
        .collect();
    for (index, request) in auxiliary.iter().enumerate() {
        if discover {
            assert!(
                request
                    .path
                    .starts_with("/backend-api/codex/models?client_version=")
            );
        } else {
            assert_eq!(request.path, "/backend-api/wham/usage");
        }
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some(if expired || index > 0 {
                "Bearer synthetic-new-access"
            } else {
                "Bearer synthetic-old-access"
            }),
        );
    }
    Ok(())
}

#[tokio::test]
async fn codex_expired_discovery_refreshes_before_upstream_request() -> anyhow::Result<()> {
    codex_auxiliary_refresh_case(true, true, "200 OK", "200 OK").await
}

#[tokio::test]
async fn codex_expired_allowance_refreshes_before_upstream_request() -> anyhow::Result<()> {
    codex_auxiliary_refresh_case(false, true, "200 OK", "200 OK").await
}

#[tokio::test]
async fn codex_discovery_401_refreshes_once_and_retries_with_new_token() -> anyhow::Result<()> {
    codex_auxiliary_refresh_case(true, false, "200 OK", "200 OK").await
}

#[tokio::test]
async fn codex_allowance_401_refreshes_once_and_retries_with_new_token() -> anyhow::Result<()> {
    codex_auxiliary_refresh_case(false, false, "200 OK", "200 OK").await
}

#[tokio::test]
async fn codex_allowance_repeated_401_marks_provider_invalid() -> anyhow::Result<()> {
    codex_auxiliary_refresh_case(false, false, "200 OK", "401 Unauthorized").await
}

#[tokio::test]
async fn codex_allowance_transient_refresh_failure_keeps_provider_valid() -> anyhow::Result<()> {
    codex_auxiliary_refresh_case(false, false, "503 Service Unavailable", "200 OK").await
}

#[tokio::test]
async fn codex_expired_allowance_refreshes_then_non_401_failure_returns_error_snapshot_and_caches_it()
-> anyhow::Result<()> {
    let server = local_tls_server(2, move |request| {
        if request.path == "/oauth/token" {
            return LocalResponse::json(json!({
                "access_token": "synthetic-new-access",
                "refresh_token": "synthetic-rotated-refresh",
                "expires_in": 3600
            }));
        }
        LocalResponse {
            status: "403 Forbidden",
            ..LocalResponse::json(json!({"error": {"message": "Verify your account to continue."}}))
        }
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["openai-codex"]).await?;
    let provider = synthetic_oauth_provider(&gateway, "openai-codex", true).await?;

    let snapshot = with_real_time_limit(gateway.admin().refresh_provider_allowance(&provider.id))
        .await??
        .context("OAuth refresh followed by non-401 error must return an error snapshot instead of None/404")?;
    assert_eq!(snapshot.status, ProviderAllowanceStatus::Error);
    assert_eq!(
        snapshot.error.as_ref().map(|error| error.category),
        Some(crate::provider_allowance::ProviderAllowanceErrorCategory::Authentication)
    );
    assert!(
        !gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid(),
        "403 must not mark OAuth credentials invalid"
    );
    let cached = gateway
        .admin()
        .get_provider_allowance(&provider.id)
        .await?
        .context("failed snapshot should be cached under the refreshed token identity")?;
    assert_eq!(cached.status, ProviderAllowanceStatus::Error);
    assert_eq!(
        cached.error.as_ref().map(|error| error.category),
        Some(crate::provider_allowance::ProviderAllowanceErrorCategory::Authentication)
    );
    let observed = with_real_time_limit(server.task).await???;
    assert_eq!(observed.len(), 2);
    assert_eq!(observed[0].path, "/oauth/token");
    assert_eq!(observed[1].path, "/backend-api/wham/usage");
    assert_eq!(
        observed[1].headers.get("authorization").map(String::as_str),
        Some("Bearer synthetic-new-access")
    );
    Ok(())
}

#[tokio::test]
async fn codex_oauth_refresh_preserves_cached_allowance_and_reconnect_clears_invalid_snapshot()
-> anyhow::Result<()> {
    let refresh_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let refresh_calls_for_server = refresh_calls.clone();
    let server = local_tls_server(4, move |request| {
        if request.path == "/backend-api/wham/usage" {
            return LocalResponse::json(json!({
                "rate_limit": {
                    "primary_window": {
                        "used_percent": 20.0,
                        "limit_window_seconds": 18000,
                        "reset_at": 1800000000
                    }
                }
            }));
        }
        if request.path == "/backend-api/wham/rate-limit-reset-credits" {
            return LocalResponse::json(json!({
                "available_count": 0,
                "credits": []
            }));
        }
        let n = refresh_calls_for_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        LocalResponse::json(json!({
            "access_token": format!("synthetic-rotated-access-{n}"),
            "refresh_token": format!("synthetic-rotated-refresh-{n}"),
            "expires_in": 3600
        }))
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["openai-codex"]).await?;
    let provider = synthetic_oauth_provider(&gateway, "openai-codex", false).await?;

    // 先拉取一次额度并写入缓存。
    let initial = with_real_time_limit(gateway.admin().refresh_provider_allowance(&provider.id))
        .await??
        .context("initial fresh allowance snapshot")?;
    assert_eq!(initial.status, ProviderAllowanceStatus::Fresh);

    // 后台/手动续期轮换 access_token、refresh_token、expires_at 与 meta 后，
    // 同一 connection_id 下的缓存快照必须保持命中，不能回退成「尚未检测」。
    with_real_time_limit(gateway.admin().reconnect_provider_oauth(&provider.id)).await??;
    let targets = gateway.admin().list_provider_allowance_targets().await?;
    let target = targets
        .iter()
        .find(|target| target.provider_id == provider.id)
        .context("codex allowance target after OAuth refresh")?;
    assert!(
        !target.refreshing,
        "pure read target list must not trigger a new refresh"
    );
    assert_eq!(
        target.snapshot.as_ref().map(|snapshot| snapshot.status),
        Some(ProviderAllowanceStatus::Fresh),
        "OAuth token refresh on the same connection must preserve cached allowance snapshot"
    );
    assert_eq!(
        gateway
            .admin()
            .lookup_provider_allowance(&provider.id)
            .await?,
        crate::provider_allowance::ProviderAllowanceLookup::Snapshot(Box::new(initial.clone()))
    );

    // 当凭据曾被标为失效并缓存了 invalid_credential_snapshot 后，
    // 重新连接成功必须清掉旧的失效快照，避免页面滞留凭据异常提示。
    let refreshed_oauth = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("refreshed oauth credential")?;
    let marked = gateway
        .storage
        .providers()
        .mark_credential_invalid(
            &provider.id,
            stravia_core::db::models::ProviderCredentialVersion {
                provider_revision: provider.revision,
                oauth_status_version: Some(refreshed_oauth.status_version),
            },
        )
        .await?;
    assert!(marked, "credential invalidation CAS should succeed");
    let invalid_targets = gateway.admin().list_provider_allowance_targets().await?;
    let invalid_target = invalid_targets
        .iter()
        .find(|target| target.provider_id == provider.id)
        .context("invalid credential target")?;
    assert_eq!(
        invalid_target
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.error.as_ref())
            .map(|error| error.category),
        Some(crate::provider_allowance::ProviderAllowanceErrorCategory::Authentication)
    );

    with_real_time_limit(gateway.admin().reconnect_provider_oauth(&provider.id)).await??;
    let recovered_targets = gateway.admin().list_provider_allowance_targets().await?;
    let recovered_target = recovered_targets
        .iter()
        .find(|target| target.provider_id == provider.id)
        .context("recovered target")?;
    assert!(
        recovered_target.snapshot.is_none(),
        "reconnecting from credential_invalid must evict stale invalid_credential_snapshot"
    );

    let observed = with_real_time_limit(server.task).await???;
    assert_eq!(observed.len(), 4);
    assert_eq!(observed[0].path, "/backend-api/wham/usage");
    assert_eq!(
        observed[1].path,
        "/backend-api/wham/rate-limit-reset-credits"
    );
    assert_eq!(observed[2].path, "/oauth/token");
    assert_eq!(observed[3].path, "/oauth/token");
    Ok(())
}

#[tokio::test]
async fn list_provider_allowance_targets_synthesizes_snapshot_for_uncached_account_hold()
-> anyhow::Result<()> {
    let server = local_tls_server(0, |_| unreachable!("no upstream requests expected")).await?;
    let (_directory, gateway) = gateway_for(&server, &["openai-codex"]).await?;
    let provider = synthetic_oauth_provider(&gateway, "openai-codex", false).await?;
    let oauth = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("oauth credential")?;

    let recorded = gateway
        .record_provider_account_hold(
            &provider.id,
            stravia_core::db::models::ProviderAccountHoldEvidence {
                provider_revision: provider.revision,
                oauth_connection_id: Some(oauth.connection_id),
                started_at_micros: chrono::Utc::now().timestamp_micros(),
                reason: stravia_vendor_sdk::AccountHoldReason::AppealRequired,
                source_operation: "infer".into(),
                account_label: Some("held-user@example.test".into()),
                action_url: Some("https://accounts.example.test/appeal".into()),
                learn_more_url: None,
            },
        )
        .await;
    assert!(recorded);

    let targets = gateway.admin().list_provider_allowance_targets().await?;
    let target = targets
        .iter()
        .find(|target| target.provider_id == provider.id)
        .context("held allowance target")?;
    assert!(!target.refreshing);
    assert_eq!(
        target.account_hold.as_ref().map(|hold| hold.reason),
        Some(stravia_vendor_sdk::AccountHoldReason::AppealRequired)
    );
    let snapshot = target
        .snapshot
        .as_ref()
        .context("uncached held provider must synthesize account_held_snapshot instead of None")?;
    assert_eq!(snapshot.status, ProviderAllowanceStatus::Error);
    assert_eq!(
        snapshot.account_label.as_deref(),
        Some("held-user@example.test")
    );
    assert_eq!(
        snapshot.account_hold.as_ref().map(|hold| hold.reason),
        Some(stravia_vendor_sdk::AccountHoldReason::AppealRequired)
    );
    assert_eq!(
        gateway
            .admin()
            .lookup_provider_allowance(&provider.id)
            .await?,
        crate::provider_allowance::ProviderAllowanceLookup::Snapshot(Box::new(snapshot.clone()))
    );

    let observed = with_real_time_limit(server.task).await???;
    assert!(observed.is_empty());
    Ok(())
}

#[tokio::test]
async fn codex_discovery_transient_refresh_failure_keeps_provider_valid() -> anyhow::Result<()> {
    codex_auxiliary_refresh_case(true, false, "503 Service Unavailable", "200 OK").await
}

#[tokio::test]
async fn codex_reconnect_recovers_after_transient_refresh_failure() -> anyhow::Result<()> {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_calls = calls.clone();
    let server = local_tls_server(2, move |_| {
        if server_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            LocalResponse {
                status: "503 Service Unavailable",
                ..LocalResponse::json(json!({"error": "temporarily_unavailable"}))
            }
        } else {
            LocalResponse::json(json!({
                "access_token": "synthetic-new-access",
                "refresh_token": "synthetic-rotated-refresh", "expires_in": 3600
            }))
        }
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["openai-codex"]).await?;
    let provider = synthetic_oauth_provider(&gateway, "openai-codex", false).await?;
    assert!(
        gateway
            .admin()
            .reconnect_provider_oauth(&provider.id)
            .await
            .is_err()
    );
    assert!(
        !gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid()
    );
    assert_eq!(
        gateway
            .storage
            .oauth_credentials()
            .get(&provider.id)
            .await?
            .context("retained Codex credential")?
            .refresh_token
            .as_deref(),
        Some("synthetic-refresh"),
    );
    gateway
        .admin()
        .reconnect_provider_oauth(&provider.id)
        .await?;
    let credential = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("reconnected Codex credential")?;
    assert_eq!(credential.access_token, "synthetic-new-access");
    assert_eq!(
        credential.refresh_token.as_deref(),
        Some("synthetic-rotated-refresh")
    );
    assert!(
        !gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid()
    );
    assert_eq!(with_real_time_limit(server.task).await???.len(), 2);
    Ok(())
}

// Only the follower uses this transparent adapter. The notification proves that
// its refresh task observed the peer's active storage lease before release.
struct PeerRefreshObservedStorage {
    inner: stravia_core::storage::traits::DynStorage,
    saw_refreshing: std::sync::atomic::AtomicBool,
    observed: Arc<Notify>,
}

impl stravia_worker::WorkerStorage for PeerRefreshObservedStorage {
    fn settings(&self) -> &dyn stravia_core::storage::SettingsStore {
        self.inner.settings()
    }
    fn workers(&self) -> &dyn stravia_core::storage::WorkerStore {
        self.inner.workers()
    }
}

impl stravia_core::storage::Storage for PeerRefreshObservedStorage {
    fn prompt_admissions(&self) -> Arc<dyn stravia_core::storage::PromptAdmissionStore> {
        self.inner.prompt_admissions()
    }
    fn vendor_plugins(&self) -> &stravia_core::plugin::PluginStore {
        self.inner.vendor_plugins()
    }
    fn providers(&self) -> &dyn stravia_core::storage::ProviderStore {
        self.inner.providers()
    }
    fn web_providers(&self) -> Option<&dyn stravia_core::storage::traits::WebProviderStore> {
        self.inner.web_providers()
    }
    fn routes(&self) -> &dyn stravia_core::storage::RouteStore {
        self.inner.routes()
    }
    fn fingerprints(&self) -> &dyn stravia_core::storage::FingerprintStore {
        self.inner.fingerprints()
    }
    fn provider_models(&self) -> &dyn stravia_core::storage::ProviderModelStore {
        self.inner.provider_models()
    }
    fn audio_transcript_derivatives(
        &self,
    ) -> &dyn stravia_core::storage::AudioTranscriptDerivativeStore {
        self.inner.audio_transcript_derivatives()
    }
    fn money(&self) -> &dyn stravia_core::storage::traits::MoneyStore {
        self.inner.money()
    }
    fn api_keys(&self) -> Option<&dyn stravia_core::storage::ApiKeyStore> {
        self.inner.api_keys()
    }
    fn auth(&self) -> Option<&dyn stravia_core::storage::AuthAccessStore> {
        self.inner.auth()
    }
    fn admin_identity(&self) -> Option<&dyn stravia_core::storage::AdminIdentityStore> {
        self.inner.admin_identity()
    }
    fn usage_stats(&self) -> &dyn stravia_core::storage::UsageStatsStore {
        self.inner.usage_stats()
    }
    fn oauth_credentials(&self) -> &dyn stravia_core::storage::traits::OAuthCredentialStore {
        self
    }
    fn bootstrap(&self) -> &dyn stravia_core::storage::StorageBootstrap {
        self.inner.bootstrap()
    }
}

#[async_trait::async_trait]
impl stravia_core::storage::traits::OAuthCredentialStore for PeerRefreshObservedStorage {
    async fn get(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<stravia_core::db::models::OAuthCredential>> {
        let credential = self.inner.oauth_credentials().get(id).await?;
        if credential
            .as_ref()
            .is_some_and(|credential| credential.status == "refreshing")
        {
            self.saw_refreshing
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(credential)
    }
    async fn upsert(
        &self,
        id: &str,
        input: stravia_core::db::models::UpsertOAuthCredential,
    ) -> anyhow::Result<stravia_core::db::models::OAuthCredential> {
        self.inner.oauth_credentials().upsert(id, input).await
    }
    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        self.inner.oauth_credentials().delete(id).await
    }
    async fn try_begin_refresh(
        &self,
        id: &str,
        version: i32,
    ) -> anyhow::Result<Option<stravia_core::db::models::OAuthCredential>> {
        self.inner
            .oauth_credentials()
            .try_begin_refresh(id, version)
            .await
    }
    async fn cancel_refresh(&self, id: &str, version: i32) -> anyhow::Result<bool> {
        self.inner
            .oauth_credentials()
            .cancel_refresh(id, version)
            .await
    }
    async fn complete_refresh(
        &self,
        id: &str,
        version: i32,
        input: stravia_core::db::models::UpsertOAuthCredential,
    ) -> anyhow::Result<stravia_core::db::models::OAuthCredential> {
        self.inner
            .oauth_credentials()
            .complete_refresh(id, version, input)
            .await
    }
    async fn fail_refresh(&self, id: &str, version: i32, message: &str) -> anyhow::Result<bool> {
        self.inner
            .oauth_credentials()
            .fail_refresh(id, version, message)
            .await
    }
    async fn list_expiring(
        &self,
        before: Duration,
    ) -> anyhow::Result<Vec<stravia_core::db::models::OAuthCredential>> {
        self.inner.oauth_credentials().list_expiring(before).await
    }
    async fn recover_stale_refreshing(&self, timeout: Duration) -> anyhow::Result<u64> {
        let recovered = self
            .inner
            .oauth_credentials()
            .recover_stale_refreshing(timeout)
            .await?;
        if self
            .saw_refreshing
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.observed.notify_one();
        }
        Ok(recovered)
    }
}

#[tokio::test]
async fn codex_cross_gateway_refresh_failure_preserves_retryable_peer_error_and_reconnects()
-> anyhow::Result<()> {
    let release = Arc::new(Notify::new());
    let response_release = release.clone();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_calls = calls.clone();
    let mut server = local_tls_server(2, move |_| {
        if server_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            LocalResponse {
                status: "503 Service Unavailable",
                release: Some(response_release.clone()),
                ..LocalResponse::json(json!({"error": "temporarily_unavailable"}))
            }
        } else {
            LocalResponse::json(json!({
                "access_token": "synthetic-new-access",
                "refresh_token": "synthetic-rotated-refresh", "expires_in": 3600
            }))
        }
    })
    .await?;
    // 共享持久库承载跨 Gateway 刷新租约；MemoryStorage 的历史池只允许绑定一次。
    let pool = stravia_core::test_support::migrated_sqlite_pool().await?;
    let storage: stravia_core::storage::traits::DynStorage =
        Arc::new(stravia_core::storage::SqliteStorage::from_pool(pool));
    let (leader_directory, leader_gateway) =
        gateway_for_storage(&server, &["openai-codex"], storage.clone())
            .await
            .context("initialize leader gateway")?;
    let observed = Arc::new(Notify::new());
    // 重新导入会先使 leader 的插件代际失效，掩盖这里要验证的跨实例刷新租约。
    let follower_gateway =
        stravia_core::plugin::test_support::gateway_from_storage_with_loopback_tls(
            GatewayConfig {
                data_dir: leader_directory.path().to_path_buf(),
                ..Default::default()
            },
            Arc::new(PeerRefreshObservedStorage {
                inner: storage.clone(),
                saw_refreshing: std::sync::atomic::AtomicBool::new(false),
                observed: observed.clone(),
            }),
            server.address,
            &server.certificate_der,
            ALLOWED_TEST_HOSTS,
            Some(Arc::new(crate::AdminRuntime::new())),
        )
        .await
        .context("initialize follower on the same installation")?;
    assert!(!Arc::ptr_eq(
        &leader_gateway.admin().oauth_refresh(),
        &follower_gateway.admin().oauth_refresh()
    ));
    let provider = synthetic_oauth_provider(&leader_gateway, "openai-codex", false)
        .await
        .context("create provider after follower startup")?;
    let before = storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("original credential")?;
    let provider_id = provider.id.clone();
    let leader = tokio::spawn(async move {
        leader_gateway
            .admin()
            .reconnect_provider_oauth(&provider_id)
            .await
    });
    let request = with_real_time_limit(server.requests.recv())
        .await?
        .context("leader token exchange")?;
    assert_eq!(request.path, "/oauth/token");
    let peer_gateway = follower_gateway.clone();
    let provider_id = provider.id.clone();
    let follower = tokio::spawn(async move {
        peer_gateway
            .admin()
            .reconnect_provider_oauth(&provider_id)
            .await
    });
    with_real_time_limit(observed.notified()).await?;
    assert_eq!(
        storage
            .oauth_credentials()
            .get(&provider.id)
            .await?
            .context("active peer lease")?
            .status,
        "refreshing"
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    release.notify_one();
    let (leader, follower) = with_real_time_limit(async { tokio::join!(leader, follower) }).await?;
    let leader_error = leader?.expect_err("leader must propagate the token endpoint failure");
    let follower_error = follower?.expect_err("peer waiter must not accept the old credential");
    for error in [&leader_error, &follower_error] {
        let runtime = error
            .downcast_ref::<stravia_vendor_runtime::RuntimeError>()
            .context("refresh failure must retain its typed runtime classification")?;
        assert!(
            runtime.is_upstream_failure(),
            "transient refresh is not an Auth failure"
        );
        assert_eq!(
            runtime.model_error_kind(),
            Some(stravia_runtime_contract::protocol::ir::AiErrorKind::ServiceUnavailable)
        );
    }
    let peer_runtime = follower_error
        .downcast_ref::<stravia_vendor_runtime::RuntimeError>()
        .unwrap();
    assert_eq!(
        peer_runtime.upstream_status(),
        None,
        "peer cannot infer the token endpoint HTTP status"
    );
    assert_eq!(peer_runtime.retry_after(), None);
    assert!(
        !follower_gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid()
    );
    let retained = storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("retained credential")?;
    assert_eq!(retained.access_token, before.access_token);
    assert_eq!(retained.refresh_token, before.refresh_token);
    assert_eq!(retained.expires_at, before.expires_at);
    assert!(
        retained
            .last_error
            .as_deref()
            .is_some_and(|error| !error.is_empty())
    );
    follower_gateway
        .admin()
        .reconnect_provider_oauth(&provider.id)
        .await
        .context("reconnect after the peer refresh failure")?;
    let credential = storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("reconnected credential")?;
    assert_eq!(credential.access_token, "synthetic-new-access");
    assert_eq!(
        credential.refresh_token.as_deref(),
        Some("synthetic-rotated-refresh")
    );
    assert!(
        !follower_gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid()
    );
    assert_eq!(with_real_time_limit(server.task).await???.len(), 2);
    Ok(())
}

// 首次 Pending 可能还在等存储读取；只有订阅已有刷新后才能取消请求或放行上游。
async fn wait_for_refresh_join(
    joined: &Notify,
    waiter: std::pin::Pin<&mut impl Future>,
) -> anyhow::Result<()> {
    with_real_time_limit(async {
        tokio::select! {
            biased;
            _ = joined.notified() => Ok(()),
            _ = waiter => anyhow::bail!("reconnect completed before joining the shared refresh"),
        }
    })
    .await?
}

async fn codex_concurrent_reconnect_case(
    cancel_waiter: bool,
    timeout_waiter: bool,
) -> anyhow::Result<()> {
    let release = Arc::new(Notify::new());
    let response_release = release.clone();
    let mut server = local_tls_server(1, move |_| LocalResponse {
        release: Some(response_release.clone()),
        ..LocalResponse::json(json!({
            "access_token": "synthetic-new-access",
            "refresh_token": "synthetic-rotated-refresh",
            "expires_in": 3600
        }))
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["openai-codex"]).await?;
    let provider = synthetic_oauth_provider(&gateway, "openai-codex", false).await?;
    let leader_gateway = gateway.clone();
    let provider_id = provider.id.clone();
    let leader = tokio::spawn(async move {
        leader_gateway
            .admin()
            .reconnect_provider_oauth(&provider_id)
            .await
    });
    let request = with_real_time_limit(server.requests.recv())
        .await?
        .context("leader token exchange observed")?;
    assert_eq!(request.path, "/oauth/token");

    let admin = gateway.admin();
    let refresh = admin.oauth_refresh();
    if timeout_waiter || cancel_waiter {
        let mut waiter = Box::pin(admin.reconnect_provider_oauth(&provider.id));
        wait_for_refresh_join(&refresh.waiter_joined, waiter.as_mut()).await?;
        if timeout_waiter {
            assert!(
                tokio::time::timeout(Duration::ZERO, waiter).await.is_err(),
                "a timed-out waiter must not receive the old credential",
            );
        } else {
            drop(waiter);
        }
    }

    // 固定先轮询持锁阻塞的请求，再解锁，确保首次 Pending 发生在加入刷新之前。
    let gate = tokio::sync::Mutex::new(());
    let guard = gate.lock().await;
    let mut survivor = Box::pin(async {
        drop(gate.lock().await);
        admin.reconnect_provider_oauth(&provider.id).await
    });
    let (joined, ()) = tokio::join!(
        biased;
        wait_for_refresh_join(&refresh.waiter_joined, survivor.as_mut()),
        async { drop(guard) },
    );
    joined?;
    release.notify_one();
    let (leader_status, survivor_status) =
        with_real_time_limit(async { tokio::join!(leader, survivor) }).await?;
    let leader_status = leader_status??;
    let survivor_status = survivor_status?;
    let credential = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .context("published concurrent refresh")?;
    assert_eq!(credential.access_token, "synthetic-new-access");
    assert_eq!(
        credential.refresh_token.as_deref(),
        Some("synthetic-rotated-refresh")
    );
    assert_ne!(
        credential.expires_at.as_deref(),
        Some("2099-01-01T00:00:00Z")
    );
    assert_eq!(leader_status.expires_at, credential.expires_at);
    assert_eq!(survivor_status.expires_at, credential.expires_at);
    assert_eq!(leader_status.status, AuthBindingStatus::Connected.as_str());
    assert_eq!(
        survivor_status.status,
        AuthBindingStatus::Connected.as_str()
    );
    assert!(
        !gateway
            .admin()
            .get_provider(&provider.id)
            .await?
            .credential_invalid()
    );
    assert_eq!(with_real_time_limit(server.task).await???.len(), 1);
    Ok(())
}

#[tokio::test]
async fn codex_concurrent_reconnects_share_one_exchange_and_new_credentials() -> anyhow::Result<()>
{
    codex_concurrent_reconnect_case(false, false).await
}

#[tokio::test]
async fn cancelling_codex_reconnect_waiter_preserves_shared_refresh() -> anyhow::Result<()> {
    codex_concurrent_reconnect_case(true, false).await
}

#[tokio::test]
async fn timing_out_codex_reconnect_waiter_preserves_shared_refresh() -> anyhow::Result<()> {
    codex_concurrent_reconnect_case(false, true).await
}

fn jwt_with_payload(payload: Value) -> String {
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&payload).expect("JWT payload"));
    format!("{header}.{body}.")
}

#[tokio::test]
async fn codex_refresh_token_login_creates_and_binds_provider() -> anyhow::Result<()> {
    let initial_access = jwt_with_payload(json!({
        "https://api.openai.com/auth": { "chatgpt_account_id": "acct_direct_1" }
    }));
    let reauth_access = jwt_with_payload(json!({
        "https://api.openai.com/auth": { "chatgpt_account_id": "acct_direct_2" }
    }));
    let reauth_access_for_server = reauth_access.clone();
    let server = local_tls_server(4, move |request| {
        if request.path == "/backend-api/wham/usage" {
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some(format!("Bearer {reauth_access_for_server}").as_str())
            );
            return LocalResponse::json(json!({
                "rate_limit": {
                    "primary_window": {
                        "used_percent": 10.0,
                        "limit_window_seconds": 18000,
                        "reset_at": 1800000000
                    }
                }
            }));
        }
        if request.path == "/backend-api/wham/rate-limit-reset-credits" {
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some(format!("Bearer {reauth_access_for_server}").as_str())
            );
            return LocalResponse::json(json!({
                "available_count": 0,
                "credits": []
            }));
        }
        assert_eq!(request.path, "/oauth/token");
        let form: BTreeMap<String, String> = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .collect();
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        let refresh = form.get("refresh_token").map(String::as_str);
        if refresh == Some("rt-codex-1") {
            LocalResponse::json(json!({
                "access_token": initial_access,
                "refresh_token": "rt-codex-rotated",
                "expires_in": 3600,
                "scope": "openid offline_access"
            }))
        } else if refresh == Some("rt-codex-2") {
            LocalResponse::json(json!({
                "access_token": reauth_access,
                "expires_in": 3600
            }))
        } else {
            panic!("unexpected codex refresh token: {refresh:?}");
        }
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["openai-codex"]).await?;

    let ready = gateway
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: "openai-codex".into(),
                channel: "codex".into(),
                provider_id: None,
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                protocol: Some("open-responses".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            " rt-codex-1 ".into(),
        )
        .await?;
    assert_eq!(ready.status, stravia_core::auth::AuthSessionStatus::Ready);

    let provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &ready.session_id,
            CreateProvider {
                name: Some("Codex Refresh".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "openai-codex".into(),
                    channel: "codex".into(),
                    protocol: Some("open-responses".into()),
                    base_url: "https://chatgpt.com/backend-api/codex".into(),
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
    let stored = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .expect("saved codex credential");
    assert_eq!(stored.refresh_token.as_deref(), Some("rt-codex-rotated"));
    let meta: Value = serde_json::from_str(&stored.meta)?;
    assert_eq!(meta["account_id"], "acct_direct_1");

    let reauth = gateway
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: "openai-codex".into(),
                channel: "codex".into(),
                provider_id: Some(provider.id.clone()),
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                protocol: Some("open-responses".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            "rt-codex-2".into(),
        )
        .await?;
    gateway
        .admin()
        .bind_provider_with_oauth_session(&provider.id, &reauth.session_id)
        .await?;
    let updated = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .expect("rebound codex credential");
    assert_eq!(updated.refresh_token.as_deref(), Some("rt-codex-2"));
    let updated_meta: Value = serde_json::from_str(&updated.meta)?;
    assert_eq!(updated_meta["account_id"], "acct_direct_2");

    gateway.shutdown().await;
    let observed = server.task.await??;
    assert_eq!(
        observed
            .iter()
            .map(|request| request.path.as_str())
            .collect::<Vec<_>>(),
        vec![
            "/oauth/token",
            "/oauth/token",
            "/backend-api/wham/usage",
            "/backend-api/wham/rate-limit-reset-credits",
        ]
    );
    Ok(())
}
