use super::*;
use crate::GatewayAdminExt;

const DEVIN_ALLOWANCE_PATH: &str = "/exa.seat_management_pb.SeatManagementService/GetUserStatus";
const DEVIN_MODELS_PATH: &str = "/exa.api_server_pb.ApiServerService/GetCliModelConfigs";
const DEVIN_MANUAL_CODE: &str = "devin-manual-code";
pub(super) const DEVIN_CONTRACT_TOKEN: &str = "devin-contract-token";

fn devin_allowance_fixture() -> Vec<u8> {
    let mut plan = Vec::new();
    plan.extend(proto_u64(1, 17));
    plan.extend(proto_string(2, "Devin Max Contract"));
    plan.extend(proto_u64(12, 100));
    plan.extend(proto_u64(13, 10));

    let mut status = Vec::new();
    status.extend(proto_len(1, &plan));
    // Proto3 omits the exhausted daily window's zero remaining percentage.
    status.extend(proto_u64(15, 33));
    status.extend(proto_u64(16, 12_500_000));
    status.extend(proto_u64(17, 2_000_000_000));
    status.extend(proto_u64(18, 2_000_100_000));

    let mut user = Vec::new();
    user.extend(proto_string(7, "devin-user@example.test"));
    user.extend(proto_len(13, &status));
    user.extend(proto_u64(28, 25));
    user.extend(proto_u64(29, 4));
    proto_len(1, &user)
}

async fn start_devin_session(
    gateway: &Gateway,
) -> anyhow::Result<stravia_core::auth::AuthSessionInitData> {
    gateway
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: "devin".into(),
                channel: "devin".into(),
                provider_id: None,
                base_url: DEVIN_BASE_URL.into(),
                protocol: Some("devin-connect".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Auto,
                redirect_uri: "http://127.0.0.1:18765/oauth/callback".into(),
                listener_port: Some(18765),
                fallback_reason: None,
            },
        )
        .await
}

/// 手动登录会产生一次真实的授权码兑换；这里应答该兑换，让其余路径复用同一个会话令牌。
pub(super) fn devin_token_response(request: &ObservedRequest) -> Option<LocalResponse> {
    (request.path == DEVIN_TOKEN_PATH).then(|| {
        LocalResponse::json(json!({
            "sessionToken": DEVIN_CONTRACT_TOKEN,
            "apiServerUrl": DEVIN_BASE_URL
        }))
    })
}

/// 走手动授权码流程登录；`server` 必须通过 `devin_token_response` 应答兑换请求。
pub(super) async fn sign_in_devin_manually(
    gateway: &Gateway,
    server: &mut LocalTlsServer,
) -> anyhow::Result<stravia_core::auth::AuthSessionInitData> {
    let authorization = gateway
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: "devin".into(),
                channel: "devin".into(),
                provider_id: None,
                base_url: DEVIN_BASE_URL.into(),
                protocol: Some("devin-connect".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: "chisel-show-auth-token".into(),
                listener_port: None,
                fallback_reason: None,
            },
        )
        .await?;
    let auth_url = authorization
        .auth_url
        .as_deref()
        .context("manual Devin authorization URL")?;
    gateway
        .admin()
        .complete_oauth_session(
            &authorization.session_id,
            AuthCompletionInput {
                input: AuthCompletionValue::Manual {
                    value: DEVIN_MANUAL_CODE.into(),
                },
            },
        )
        .await?;
    let exchange = tokio::time::timeout(Duration::from_secs(10), server.requests.recv())
        .await?
        .context("manual Devin code exchange")?;
    assert_eq!(exchange.path, DEVIN_TOKEN_PATH);
    let body: Value = serde_json::from_slice(&exchange.body)?;
    assert_eq!(body["code"], DEVIN_MANUAL_CODE);
    let verifier = body["codeVerifier"].as_str().context("PKCE verifier")?;
    assert_eq!(
        query_parameter(auth_url, "code_challenge")?,
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()))
    );
    Ok(authorization)
}

pub(super) fn devin_oauth_provider(name: &str) -> CreateProvider {
    CreateProvider {
        name: Some(name.into()),
        source: ProviderSourceInput::Custom {
            vendor: "devin".into(),
            channel: "devin".into(),
            protocol: Some("devin-connect".into()),
            base_url: DEVIN_BASE_URL.into(),
            models_source: None,
            static_models: None,
        },
        credential: ProviderCredentialInput::None,
        vendor_options: Default::default(),
        rpm_limit: None,
        proxy_mode: "none".into(),
    }
}

#[tokio::test]
async fn guard_save_after_suspension_submission_gets_successor_evidence() -> anyhow::Result<()> {
    let release_successor = Arc::new(Notify::new());
    let server_release = release_successor.clone();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_calls = calls.clone();
    let mut server = local_tls_server(3, move |request| {
        if let Some(response) = devin_token_response(request) {
            return response;
        }
        let successor = server_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 0;
        // Devin retains exhausted daily/weekly windows, unlike DeepSeek's
        // zero-balance currency filtering. Omitted percentages are proto3 zero.
        let mut plan = proto_u64(1, 17);
        plan.extend(proto_string(2, "Guard publication contract"));
        plan.extend(proto_u64(12, 100));
        plan.extend(proto_u64(13, 10));
        let mut status = proto_len(1, &plan);
        if successor {
            status.extend(proto_u64(14, 10));
        }
        status.extend(proto_u64(17, 2_000_000_000));
        status.extend(proto_u64(18, 2_000_100_000));
        let user = proto_len(13, &status);
        let mut response = LocalResponse::protobuf(proto_len(1, &user));
        if successor {
            response.release = Some(server_release.clone());
        }
        response
    })
    .await?;
    // Exercise the production SQLite provider repository while retaining an
    // independently gateable memory sample store for the publication boundary.
    let directory = tempfile::tempdir()?;
    let pool = stravia_core::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let gateway = stravia_core::plugin::test_support::gateway_from_storage_with_loopback_tls(
        GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(stravia_core::storage::SqliteStorage::from_pool(pool)),
        server.address,
        &server.certificate_der,
        ALLOWED_TEST_HOSTS,
        Some(Arc::new(crate::AdminRuntime::with_memory_samples())),
    )
    .await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "devin").await?;
    let authorization = sign_in_devin_manually(&gateway, &mut server).await?;
    let provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &authorization.session_id,
            devin_oauth_provider("Guard publication barrier"),
        )
        .await?;
    let samples = gateway.admin().allowance_samples();
    let crate::provider_allowance::AllowanceSampleStore::Memory(rows) = &samples else {
        panic!("memory gateway must use the real memory sample store")
    };
    // This is the real sample-store write lock: hold A after its suspension
    // submission but before forecasts/cache publication, without blocking guards.
    let publication_gate = rows.write().await;
    let first = gateway
        .admin()
        .replace_provider_allowance_guards(&provider.id, vec!["daily".into()])
        .await
        .context("guard successor regression: saving A guard keys")?
        .unwrap();
    assert!(first.target.refreshing);
    let request = tokio::time::timeout(Duration::from_secs(10), server.requests.recv())
        .await
        .context("guard successor regression: waiting for first upstream request")?
        .expect("first allowance request");
    assert_eq!(request.path, DEVIN_ALLOWANCE_PATH);
    // Observe committed consumer-visible evidence, not inflight internals.
    // The lifecycle also consumes state.changed(), so its Notify cannot serve
    // as an exclusive test gate. This bounded yield loop waits only for proof
    // that A submitted; the held real sample lock keeps its publication pending.
    let submitted = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(suspension) = gateway
                .admin()
                .get_provider_allowance_suspension(&provider.id)
                .await?
            {
                break Ok::<_, anyhow::Error>(suspension);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("guard successor regression: waiting for A persisted suspension")??;
    assert_eq!(submitted.triggered_keys, vec!["daily"]);
    let keys = vec!["daily".into(), "weekly".into()];
    let saved = tokio::time::timeout(
        Duration::from_secs(5),
        gateway
            .admin()
            .replace_provider_allowance_guards(&provider.id, keys),
    )
    .await
    .context("guard successor regression: waiting for B guard save")??
    .unwrap();
    assert_eq!(saved.keys, vec!["daily", "weekly"]);
    assert!(saved.target.refreshing);
    // C must merge with B while B waits for A's complete publication.
    let merged = tokio::time::timeout(
        Duration::from_secs(5),
        gateway
            .admin()
            .replace_provider_allowance_guards(&provider.id, saved.keys.clone()),
    )
    .await
    .context("guard successor regression: waiting for C guard save")??
    .unwrap();
    assert_eq!(merged.keys, saved.keys);
    assert!(server.requests.try_recv().is_err());
    let gw = gateway.clone();
    let id = provider.id.clone();
    let mut pending = tokio::spawn(async move { gw.admin().get_provider_allowance(&id).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut pending)
            .await
            .is_err()
    );
    drop(publication_gate);
    let request = tokio::time::timeout(Duration::from_secs(10), server.requests.recv())
        .await
        .context("guard successor regression: waiting for successor upstream request")?
        .expect("successor allowance request");
    assert_eq!(request.path, DEVIN_ALLOWANCE_PATH);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    // A's cleanup must not remove B: a later GET still joins held B, not A's cache.
    let gw = gateway.clone();
    let id = provider.id.clone();
    let mut later = tokio::spawn(async move { gw.admin().get_provider_allowance(&id).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut later)
            .await
            .is_err()
    );
    release_successor.notify_one();
    let snapshot = tokio::time::timeout(Duration::from_secs(10), pending)
        .await
        .context("guard successor regression: waiting for B snapshot")???
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), later)
            .await
            .context("guard successor regression: waiting for later GET snapshot")???
            .unwrap(),
        snapshot
    );
    assert_eq!(snapshot.status, ProviderAllowanceStatus::Fresh);
    let daily = snapshot
        .allowances
        .iter()
        .find(|item| item.key == "daily")
        .unwrap();
    assert_eq!(daily.used_percent, Some(90.0));
    assert!(
        snapshot
            .allowances
            .iter()
            .filter(|item| matches!(item.key.as_str(), "daily" | "weekly"))
            .all(|item| item.guarded)
    );
    assert_eq!(
        snapshot.suspension.as_ref().unwrap().triggered_keys,
        vec!["weekly"]
    );
    assert_eq!(
        gateway
            .admin()
            .get_provider_allowance_suspension(&provider.id)
            .await?
            .unwrap()
            .triggered_keys,
        vec!["weekly"]
    );
    assert_eq!(
        gateway
            .admin()
            .get_provider_allowance(&provider.id)
            .await?
            .unwrap(),
        snapshot
    );
    // 一次授权码兑换加两次额度请求。
    assert_eq!(server.task.await??.len(), 3);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn devin_slow_model_discovery_publishes_the_confirmed_inventory() -> anyhow::Result<()> {
    let release = Arc::new(Notify::new());
    let server_release = Arc::clone(&release);
    let mut config = proto_string(1, "Delayed catalog model");
    config.extend(proto_string(22, "contract-delayed-model"));
    config.extend(proto_len(23, &proto_string(23, "contract-delayed-model")));
    let body = proto_len(1, &config);
    let mut server = local_tls_server(2, move |request| {
        if let Some(response) = devin_token_response(request) {
            return response;
        }
        let mut response = LocalResponse::protobuf(body.clone());
        response.release = Some(Arc::clone(&server_release));
        response
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["devin"]).await?;
    let authorization = sign_in_devin_manually(&gateway, &mut server).await?;
    let provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &authorization.session_id,
            devin_oauth_provider("Devin slow discovery"),
        )
        .await?;
    tokio::time::pause();
    gateway
        .start_provider_model_sync(tokio::time::Instant::now())
        .await?;
    // 先唤醒首批，再跨过逐项延迟；TLS 往返仍留在暂停的时钟内。
    tokio::time::advance(Duration::from_secs(15) + Duration::from_millis(1)).await;
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_secs(1)).await;
    let request = with_real_time_limit(server.requests.recv())
        .await?
        .expect("Devin discovery request");
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, DEVIN_MODELS_PATH);
    let admin = gateway.admin();
    let mut sync = std::pin::pin!(admin.sync_provider_models(&provider.id));
    assert!(futures::poll!(sync.as_mut()).is_pending());
    // Cross the old 30-second limit without reducing the production budget.
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(futures::poll!(sync.as_mut()).is_pending());
    release.notify_one();
    let summary = with_real_time_limit(sync).await??;
    tokio::time::resume();
    assert_eq!(
        summary.outcome,
        stravia_core::provider_models::ModelChangeOutcome::Success
    );
    assert_eq!(
        summary.source,
        stravia_core::provider_models::ModelChangeSource::AutomaticSync,
        "manual checks must join the scheduled discovery instead of issuing another request"
    );
    let state = gateway
        .admin()
        .provider_model_sync_state(&provider.id)
        .await?;
    assert_eq!(state.last_check.as_ref(), Some(&summary));
    let inventory = gateway.admin().list_provider_models(&provider.id).await?;
    assert!(
        inventory
            .models
            .iter()
            .any(|model| model.id == "contract-delayed-model"),
        "the delayed upstream model must be saved, not replaced by static fallback"
    );
    server.task.await??;
    Ok(())
}

#[tokio::test]
async fn devin_allowance_uses_real_tls_protobuf_request_and_decodes_credit_windows()
-> anyhow::Result<()> {
    let mut server = local_tls_server(2, |request| {
        devin_token_response(request)
            .unwrap_or_else(|| LocalResponse::protobuf(devin_allowance_fixture()))
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["devin"]).await?;
    let authorization = sign_in_devin_manually(&gateway, &mut server).await?;
    let provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &authorization.session_id,
            devin_oauth_provider("Devin TLS allowance"),
        )
        .await?;

    let snapshot = gateway
        .admin()
        .refresh_provider_allowance(&provider.id)
        .await?
        .expect("Devin supports allowance");
    assert_eq!(snapshot.status, ProviderAllowanceStatus::Fresh);
    assert_eq!(snapshot.plan_label.as_deref(), Some("Devin Max Contract"));
    assert_eq!(
        snapshot.account_label.as_deref(),
        Some("devin-user@example.test")
    );
    let daily = snapshot
        .allowances
        .iter()
        .find(|allowance| allowance.key == "daily")
        .expect("exhausted daily window");
    assert_eq!(daily.used_percent, Some(100.0));
    assert_eq!(daily.condition, Some(AllowanceCondition::Exhausted));
    assert_eq!(daily.reset_at, Some(2_000_000_000_000));
    let weekly = snapshot
        .allowances
        .iter()
        .find(|allowance| allowance.key == "weekly")
        .expect("weekly window");
    assert_eq!(weekly.used_percent, Some(67.0));
    assert_eq!(weekly.reset_at, Some(2_000_100_000_000));
    let prompt = snapshot
        .allowances
        .iter()
        .find(|allowance| allowance.key == "prompt_credits")
        .expect("prompt credit allowance");
    assert_eq!(prompt.used.as_ref().map(|amount| amount.value), Some(25.0));
    assert_eq!(
        prompt.limit.as_ref().map(|amount| amount.value),
        Some(100.0)
    );
    assert_eq!(
        prompt.remaining.as_ref().map(|amount| amount.value),
        Some(75.0)
    );
    assert_eq!(prompt.used_percent, Some(25.0));
    let flow = snapshot
        .allowances
        .iter()
        .find(|allowance| allowance.key == "flow_credits")
        .expect("flow credit allowance");
    assert_eq!(
        flow.remaining.as_ref().map(|amount| amount.value),
        Some(6.0)
    );
    let balance = snapshot
        .allowances
        .iter()
        .find(|allowance| allowance.key == "balance_usd")
        .expect("USD balance");
    assert_eq!(
        balance.remaining.as_ref().map(|amount| amount.value),
        Some(12.5)
    );

    let request = server.requests.recv().await.expect("Devin request");
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, DEVIN_ALLOWANCE_PATH);
    assert_eq!(
        request.headers.get("host").map(String::as_str),
        Some(DEVIN_HOST)
    );
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Basic devin-contract-token-devin-contract-token")
    );
    assert_eq!(
        request.headers.get("content-type").map(String::as_str),
        Some("application/proto")
    );
    assert_eq!(
        request
            .headers
            .get("connect-protocol-version")
            .map(String::as_str),
        Some("1")
    );
    assert!(
        request
            .body
            .windows("devin-contract-token".len())
            .any(|window| window == b"devin-contract-token")
    );
    server.task.await??;
    Ok(())
}

#[tokio::test]
async fn devin_manual_flow_opens_the_cli_code_page_and_exchanges_the_pasted_code()
-> anyhow::Result<()> {
    let mut server = local_tls_server(1, |request| {
        devin_token_response(request).expect("only the code exchange is expected")
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["devin"]).await?;
    let authorization = sign_in_devin_manually(&gateway, &mut server).await?;

    // 与 `devin auth login --force-manual-token-flow` 相同：app.devin.ai 授权页，
    // 不带 redirect_uri，页面直接展示可粘贴的授权码。
    let auth_url = reqwest::Url::parse(authorization.auth_url.as_deref().expect("auth URL"))?;
    assert_eq!(
        auth_url.origin().ascii_serialization(),
        "https://app.devin.ai"
    );
    assert_eq!(auth_url.path(), "/auth/cli/continue");
    assert_eq!(
        query_parameter(auth_url.as_str(), "code_challenge_method")?,
        "S256"
    );
    assert_eq!(query_parameter(auth_url.as_str(), "cli_pkce_marker")?, "1");
    assert!(auth_url.query_pairs().all(|(key, _)| key != "redirect_uri"));

    let provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &authorization.session_id,
            devin_oauth_provider("Devin manual code"),
        )
        .await?;
    let credential = gateway
        .storage
        .oauth_credentials()
        .get(&provider.id)
        .await?
        .expect("manual OAuth credential");
    assert_eq!(credential.access_token, DEVIN_CONTRACT_TOKEN);
    server.task.await??;
    Ok(())
}

#[tokio::test]
async fn devin_manual_input_without_a_code_is_rejected_before_any_exchange() -> anyhow::Result<()> {
    let mut server = local_tls_server(1, |request| {
        devin_token_response(request).expect("only the code exchange is expected")
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["devin"]).await?;
    let session = gateway
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: "devin".into(),
                channel: "devin".into(),
                provider_id: None,
                base_url: DEVIN_BASE_URL.into(),
                protocol: Some("devin-connect".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: "chisel-show-auth-token".into(),
                listener_port: None,
                fallback_reason: None,
            },
        )
        .await?;
    gateway
        .admin()
        .complete_oauth_session(
            &session.session_id,
            AuthCompletionInput {
                input: AuthCompletionValue::Manual {
                    value: "https://app.devin.ai/somewhere?state=abc".into(),
                },
            },
        )
        .await
        .expect_err("a URL without a code is not an authorization code");
    assert!(server.requests.try_recv().is_err());
    gateway
        .admin()
        .cancel_oauth_session(&session.session_id)
        .await?;
    gateway.shutdown().await;
    server.task.abort();
    Ok(())
}

#[tokio::test]
async fn devin_pkce_exchanges_are_session_isolated_and_bind_their_own_credentials()
-> anyhow::Result<()> {
    let mut server = local_tls_server(2, |request| {
        let body: Value = serde_json::from_slice(&request.body).expect("OAuth JSON body");
        let code = body["code"].as_str().expect("authorization code");
        LocalResponse::json(json!({
            "sessionToken": format!("token-for-{code}"),
            "refreshToken": format!("refresh-for-{code}"),
            "expiresIn": 3600,
            "scope": "openid offline_access",
            "apiServerUrl": DEVIN_BASE_URL
        }))
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["devin"]).await?;
    let first = start_devin_session(&gateway).await?;
    let second = start_devin_session(&gateway).await?;
    let first_url = first.auth_url.as_deref().expect("first authorization URL");
    let second_url = second
        .auth_url
        .as_deref()
        .expect("second authorization URL");
    let first_state = query_parameter(first_url, "state")?;
    let second_state = query_parameter(second_url, "state")?;
    assert_ne!(first_state, second_state);
    assert_ne!(
        query_parameter(first_url, "code_challenge")?,
        query_parameter(second_url, "code_challenge")?
    );

    let crossed = gateway
        .admin()
        .complete_oauth_session(
            &first.session_id,
            AuthCompletionInput {
                input: AuthCompletionValue::CallbackUrl {
                    value: format!(
                        "http://127.0.0.1:18765/oauth/callback?code=crossed&state={second_state}"
                    ),
                },
            },
        )
        .await
        .expect_err("a different session state must not exchange");
    assert!(crossed.to_string().contains("STATE_MISMATCH"));
    assert!(server.requests.try_recv().is_err());

    for (session, state, code) in [
        (&first, first_state.as_str(), "first-code"),
        (&second, second_state.as_str(), "second-code"),
    ] {
        let status = gateway
            .admin()
            .complete_oauth_session(
                &session.session_id,
                AuthCompletionInput {
                    input: AuthCompletionValue::CallbackUrl {
                        value: format!(
                            "http://127.0.0.1:18765/oauth/callback?code={code}&state={state}"
                        ),
                    },
                },
            )
            .await?;
        assert!(matches!(status, AuthSessionStatusData::Ready { .. }));
    }

    let first_request = server.requests.recv().await.expect("first exchange");
    let second_request = server.requests.recv().await.expect("second exchange");
    for (request, auth_url, expected_code) in [
        (&first_request, first_url, "first-code"),
        (&second_request, second_url, "second-code"),
    ] {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, DEVIN_TOKEN_PATH);
        assert_eq!(
            request.headers.get("host").map(String::as_str),
            Some(DEVIN_HOST)
        );
        assert_eq!(
            request
                .headers
                .get("connect-protocol-version")
                .map(String::as_str),
            Some("1")
        );
        let body: Value = serde_json::from_slice(&request.body)?;
        assert_eq!(body["code"], expected_code);
        let verifier = body["codeVerifier"].as_str().expect("PKCE verifier");
        let expected_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(
            query_parameter(auth_url, "code_challenge")?,
            expected_challenge
        );
    }

    let first_provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &first.session_id,
            devin_oauth_provider("first isolated Devin"),
        )
        .await?;
    let second_provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &second.session_id,
            devin_oauth_provider("second isolated Devin"),
        )
        .await?;
    let first_credential = gateway
        .storage
        .oauth_credentials()
        .get(&first_provider.id)
        .await?
        .expect("first OAuth credential");
    let second_credential = gateway
        .storage
        .oauth_credentials()
        .get(&second_provider.id)
        .await?
        .expect("second OAuth credential");
    assert_eq!(first_credential.access_token, "token-for-first-code");
    assert_eq!(second_credential.access_token, "token-for-second-code");
    assert_ne!(
        first_credential.access_token,
        second_credential.access_token
    );
    for provider in [&first_provider, &second_provider] {
        let status = gateway
            .admin()
            .get_provider_oauth_status(&provider.id)
            .await?;
        assert_eq!(status.status, AuthBindingStatus::Connected.as_str());
        assert_eq!(status.resource_url.as_deref(), Some(DEVIN_BASE_URL));
    }
    server.task.await??;
    Ok(())
}

#[tokio::test]
async fn cancelling_a_devin_exchange_prevents_a_late_tls_callback_from_restoring_it()
-> anyhow::Result<()> {
    let release = Arc::new(Notify::new());
    let response_release = Arc::clone(&release);
    let mut server = local_tls_server(1, move |_| LocalResponse {
        status: "200 OK",
        content_type: "application/json",
        body: serde_json::to_vec(&json!({
            "sessionToken": "late-session-token",
            "apiServerUrl": DEVIN_BASE_URL
        }))
        .expect("fixture JSON"),
        release: Some(Arc::clone(&response_release)),
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["devin"]).await?;
    let session = start_devin_session(&gateway).await?;
    let auth_url = session.auth_url.as_deref().expect("authorization URL");
    let state = query_parameter(auth_url, "state")?;
    let session_id = session.session_id.clone();
    let completing_gateway = gateway.clone();
    let completion = tokio::spawn(async move {
        completing_gateway
            .admin()
            .complete_oauth_session(
                &session_id,
                AuthCompletionInput {
                    input: AuthCompletionValue::CallbackUrl {
                        value: format!(
                            "http://127.0.0.1:18765/oauth/callback?code=late-code&state={state}"
                        ),
                    },
                },
            )
            .await
    });

    let request = server.requests.recv().await.expect("in-flight exchange");
    assert_eq!(request.path, DEVIN_TOKEN_PATH);
    gateway
        .admin()
        .cancel_oauth_session(&session.session_id)
        .await?;
    release.notify_one();
    let completion_error = completion
        .await?
        .expect_err("a cancelled session must reject its late exchange result");
    assert!(
        completion_error.to_string().contains("not found")
            || completion_error.to_string().contains("cancel")
    );
    assert!(
        !gateway
            .auth_sessions
            .read()
            .await
            .contains_key(&session.session_id)
    );
    assert!(
        gateway
            .admin()
            .get_oauth_session_status(&session.session_id)
            .await
            .is_err()
    );
    server.task.await??;
    Ok(())
}
