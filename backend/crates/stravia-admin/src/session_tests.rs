use super::*;
use crate::GatewayAdminExt;
use serde_json::json;
use stravia_core::auth::{
    AuthCompletionInput, AuthCompletionValue, AuthSessionCandidate, AuthSessionInitData,
    OAuthCallbackMode, OAuthSessionStartOptions,
};
use stravia_core::config::GatewayConfig;
use uuid::Uuid;

const FAR_FUTURE_RFC3339: &str = "2099-01-01T00:00:00Z";
const PAST_RFC3339: &str = "2000-01-01T00:00:00Z";
const FIXTURE_RUNTIME_URL: &str = "https://fixture.example/oauth";

#[tokio::test]
async fn manual_oauth_session_exposes_its_effective_callback_contract() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let init = init_oauth_session(&gw).await?;

    assert_eq!(init.callback_mode, OAuthCallbackMode::Manual);
    assert_eq!(init.redirect_uri, "http://localhost:1457/auth/callback");
    assert_eq!(init.listener_state, "not_started");
    assert_eq!(init.listener_port, None);
    assert_eq!(init.fallback_reason, None);
    assert!(init.auth_url.as_deref().is_some_and(|url| {
        url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A1457%2Fauth%2Fcallback")
    }));

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn declared_manual_input_is_validated_by_the_guest() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let init = gw
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: "fixture.core-test".into(),
                channel: "oauth-manual".into(),
                provider_id: None,
                base_url: FIXTURE_RUNTIME_URL.into(),
                protocol: None,
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: "http://localhost:1457/auth/callback".into(),
                listener_port: None,
                fallback_reason: None,
            },
        )
        .await?;

    assert_eq!(
        init.manual_input.as_ref().map(|input| input.input_type),
        Some(stravia_vendor_sdk::AuthManualInputType::Text)
    );
    // 没有授权码的输入由 guest 拒绝，不触发任何上游兑换；会话保持可重试。
    gw.admin()
        .complete_oauth_session(
            &init.session_id,
            AuthCompletionInput {
                input: AuthCompletionValue::Manual {
                    value: "https://fixture.example/auth?state=test-state".into(),
                },
            },
        )
        .await
        .expect_err("input without an authorization code must be rejected by the guest");
    assert!(
        gw.admin()
            .get_auth_session_record(&init.session_id)
            .await?
            .is_some()
    );
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn oauth_session_is_shared_across_admin_instances_and_cancel_deletes_it() -> anyhow::Result<()>
{
    let (data_dir, gw) = build_gateway().await?;

    let init = init_oauth_session(&gw).await?;
    let status = gw
        .admin()
        .get_oauth_session_status(&init.session_id)
        .await?;
    assert!(matches!(status, AuthSessionStatusData::Pending { .. }));

    gw.admin().cancel_oauth_session(&init.session_id).await?;
    assert!(
        gw.admin()
            .get_auth_session_record(&init.session_id)
            .await?
            .is_none()
    );

    let err = gw
        .admin()
        .get_oauth_session_status(&init.session_id)
        .await
        .expect_err("cancelled session should be removed");
    assert!(err.to_string().contains("auth session not found"));

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn invalid_callback_keeps_session_pending_for_retry() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;

    let init = init_oauth_session(&gw).await?;
    gw.admin()
        .complete_oauth_session(
            &init.session_id,
            AuthCompletionInput {
                input: AuthCompletionValue::CallbackUrl {
                    value: "http://localhost:1457/auth/callback?code=test-code&state=wrong-state"
                        .to_string(),
                },
            },
        )
        .await
        .expect_err("invalid callback state should fail the exchange");

    let session = gw
        .admin()
        .get_auth_session_record(&init.session_id)
        .await?
        .expect("retryable session remains available");
    assert_eq!(session.status, AuthSessionStatus::Pending.as_str());
    assert!(matches!(
        gw.admin()
            .get_oauth_session_status(&init.session_id)
            .await?,
        AuthSessionStatusData::Pending {
            ref error_code,
            ..
        } if error_code.as_deref() == Some("AUTH_CALLBACK_STATE_MISMATCH")
    ));

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn denied_oauth_callback_becomes_a_terminal_session_error() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let init = init_oauth_session(&gw).await?;
    let state = reqwest::Url::parse(init.auth_url.as_deref().expect("authorization URL"))?
        .query_pairs()
        .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
        .expect("authorization URL should contain state");

    gw.admin()
        .complete_oauth_session(
            &init.session_id,
            AuthCompletionInput {
                input: AuthCompletionValue::CallbackUrl {
                    value: format!(
                        "http://localhost:1457/auth/callback?error=access_denied&error_description=Denied&state={state}"
                    ),
                },
            },
        )
        .await
        .expect_err("access denial must fail completion");

    let status = gw
        .admin()
        .get_oauth_session_status(&init.session_id)
        .await?;
    assert!(matches!(
        status,
        AuthSessionStatusData::Error { ref code, .. } if code == "AUTH_ACCESS_DENIED"
    ));

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn oauth_completion_claim_allows_only_one_exchange() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let init = init_oauth_session(&gw).await?;

    let claimed = gw
        .admin()
        .claim_pending_auth_session(&init.session_id)
        .await?;
    assert_eq!(claimed.status, AuthSessionStatus::Exchanging.as_str());
    assert!(matches!(
        gw.admin()
            .update_oauth_session_proxy(&init.session_id, "system")
            .await?,
        AuthSessionStatusData::Exchanging { .. }
    ));
    assert_eq!(
        gw.admin()
            .get_auth_session_record(&init.session_id)
            .await?
            .expect("exchanging session")
            .proxy_mode,
        "system"
    );

    let error = gw
        .admin()
        .claim_pending_auth_session(&init.session_id)
        .await
        .expect_err("a second completion must not exchange the same code");
    assert!(error.to_string().contains("AUTH_COMPLETION_IN_PROGRESS"));

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn pending_oauth_session_uses_the_latest_proxy_setting() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let init = init_oauth_session(&gw).await?;

    gw.admin()
        .update_oauth_session_proxy(&init.session_id, "system")
        .await?;
    let session = gw
        .admin()
        .get_auth_session_record(&init.session_id)
        .await?
        .expect("pending session");
    assert_eq!(session.proxy_mode, "system");

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn completing_a_ready_session_is_idempotent() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let init = init_oauth_session(&gw).await?;
    seed_ready_session(
        &gw.admin(),
        &init.session_id,
        CredentialBundle {
            access_token: Some("ready-token".to_string()),
            expires_at: Some(FAR_FUTURE_RFC3339.to_string()),
            ..Default::default()
        },
    )
    .await?;

    let status = gw
        .admin()
        .complete_oauth_session(
            &init.session_id,
            AuthCompletionInput {
                input: AuthCompletionValue::CallbackUrl {
                    value: "http://localhost:1457/auth/callback?code=unused&state=unused"
                        .to_string(),
                },
            },
        )
        .await?;
    assert!(matches!(status, AuthSessionStatusData::Ready { .. }));

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn unsafe_auth_session_url_update_is_atomic() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let init = init_oauth_session(&gw).await?;
    let original = gw
        .admin()
        .get_auth_session_record(&init.session_id)
        .await?
        .expect("authentication session should exist");

    let unsafe_updates = [
        (Some("javascript:alert('session-secret')"), None),
        (
            Some("data:text/html,<script>alert('session-secret')</script>"),
            None,
        ),
        (Some("/relative/authorize"), None),
        (Some("https://"), None),
        (
            Some("https://client:super-secret@example.com/authorize"),
            None,
        ),
        (
            Some("https://accounts.example.com/device"),
            Some("javascript:alert('session-secret')"),
        ),
    ];
    for (verification_uri, verification_uri_complete) in unsafe_updates {
        let error = gw
            .admin()
            .update_auth_session_record(
                &init.session_id,
                UpdateAuthSession {
                    status: Some(AuthSessionStatus::Ready.as_str().to_string()),
                    user_code: Some("changed-code".to_string()),
                    verification_uri: verification_uri.map(str::to_string),
                    verification_uri_complete: verification_uri_complete.map(str::to_string),
                    ..Default::default()
                },
            )
            .await
            .expect_err("unsafe browser URL should be rejected");
        assert!(!error.to_string().contains("session-secret"));
        assert!(!error.to_string().contains("super-secret"));

        let current = gw
            .admin()
            .get_auth_session_record(&init.session_id)
            .await?
            .expect("authentication session should remain available");
        assert_eq!(current.status, original.status);
        assert_eq!(current.user_code, original.user_code);
        assert_eq!(current.verification_uri, original.verification_uri);
        assert_eq!(
            current.verification_uri_complete,
            original.verification_uri_complete
        );
        assert_eq!(current.updated_at, original.updated_at);
    }

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn auth_session_url_updates_accept_https_and_loopback_http() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let init = init_oauth_session(&gw).await?;
    let verification_uri = "https://accounts.example.com/device";
    let verification_uri_complete = "http://localhost:1457/authorize?user_code=public-device-code";

    let updated = gw
        .admin()
        .update_auth_session_record(
            &init.session_id,
            UpdateAuthSession {
                verification_uri: Some(verification_uri.to_string()),
                verification_uri_complete: Some(verification_uri_complete.to_string()),
                ..Default::default()
            },
        )
        .await?;

    assert_eq!(updated.verification_uri.as_deref(), Some(verification_uri));
    assert_eq!(
        updated.verification_uri_complete.as_deref(),
        Some(verification_uri_complete)
    );
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn timeout_and_cleanup_remove_expired_sessions() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;

    let timed_out = init_oauth_session(&gw).await?;
    gw.admin()
        .update_auth_session_record(
            &timed_out.session_id,
            UpdateAuthSession {
                expires_at: Some(PAST_RFC3339.to_string()),
                ..Default::default()
            },
        )
        .await?;

    let status = gw
        .admin()
        .get_oauth_session_status(&timed_out.session_id)
        .await?;
    assert!(matches!(
        status,
        AuthSessionStatusData::Error { ref code, .. } if code == "AUTH_TIMEOUT"
    ));
    assert!(
        gw.admin()
            .get_auth_session_record(&timed_out.session_id)
            .await?
            .is_none()
    );

    let stale_ready = init_oauth_session(&gw).await?;
    seed_ready_session(
        &gw.admin(),
        &stale_ready.session_id,
        CredentialBundle {
            access_token: Some("stale-access-token".to_string()),
            refresh_token: Some("stale-refresh-token".to_string()),
            expires_at: Some(PAST_RFC3339.to_string()),
            resource_url: None,
            subject_id: None,
            scopes: vec![],
            raw: json!({ "access_token": "stale-access-token" }),
        },
    )
    .await?;

    let removed = gw.admin().cleanup_auth_sessions().await?;
    assert_eq!(removed, 1);
    assert!(
        gw.admin()
            .get_auth_session_record(&stale_ready.session_id)
            .await?
            .is_none()
    );

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn ready_session_is_single_use_and_provider_status_exposes_runtime_url() -> anyhow::Result<()>
{
    let (data_dir, gw) = build_gateway().await?;

    let init = init_oauth_session(&gw).await?;
    seed_ready_session(
        &gw.admin(),
        &init.session_id,
        CredentialBundle {
            access_token: Some("test-access-token".to_string()),
            refresh_token: Some("test-refresh-token".to_string()),
            expires_at: Some(FAR_FUTURE_RFC3339.to_string()),
            resource_url: None,
            subject_id: Some("acct_test".to_string()),
            scopes: vec!["openid".to_string(), "offline_access".to_string()],
            raw: json!({ "access_token": "test-access-token" }),
        },
    )
    .await?;

    let provider = gw
        .admin()
        .create_provider_with_oauth_session(&init.session_id, oauth_provider_input(&gw).await?)
        .await?;

    assert_eq!(provider.effective_auth_mode(), "oauth");
    assert_eq!(provider.base_url, FIXTURE_RUNTIME_URL);
    assert!(
        gw.admin()
            .get_auth_session_record(&init.session_id)
            .await?
            .is_none()
    );

    let err = gw
        .admin()
        .create_provider_with_oauth_session(&init.session_id, oauth_provider_input(&gw).await?)
        .await
        .expect_err("consumed ready session should not be reusable");
    assert!(err.to_string().contains("auth session not found"));

    let status = gw.admin().get_provider_oauth_status(&provider.id).await?;
    assert_eq!(status.status, AuthBindingStatus::Connected.as_str());
    assert_eq!(status.resource_url.as_deref(), Some(FIXTURE_RUNTIME_URL));

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn late_device_poll_cannot_refill_a_claimed_session() -> anyhow::Result<()> {
    let (_dir, gw) = build_gateway().await?;
    let admin = gw.admin();
    let id = init_oauth_session(&gw).await?.session_id;
    let session = admin.get_auth_session_record(&id).await?.unwrap();
    let runtime = session.vendor_runtime.unwrap();
    let (_, operation, _) = gw.vendor_plugins.acquire(&session.driver_key)?;
    let poll = || {
        let publication = operation.publication_fence(
            runtime.cancellation.clone(),
            stravia_runtime_contract::Deadline::fixed(
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            ),
        );
        let bundle = CredentialBundle {
            access_token: Some(Uuid::new_v4().to_string()),
            ..Default::default()
        };
        admin.publish_device_credentials(&id, bundle, publication)
    };
    let late = poll();
    tokio::pin!(late);
    poll().await?;
    let winner = admin
        .get_auth_session_record(&id)
        .await?
        .unwrap()
        .result_json;
    let mut claim = runtime.publication.clone().try_lock_owned()?;
    assert!(claim.take().is_some());
    // 领取期间的 Poll 必须读取首个结果，而非等待 publication 解锁后填回。
    assert!(matches!(
        futures::poll!(&mut late),
        std::task::Poll::Ready(Ok(AuthSessionStatusData::Ready { .. }))
    ));
    let reading = gw.auth_sessions.read().await;
    assert!(reading.get(&id).unwrap().result_json == winner);
    let remove = crate::provider_connection::remove_claimed_session(&gw, &id, claim);
    tokio::pin!(remove);
    assert!(futures::poll!(&mut remove).is_pending());
    assert!(runtime.publication.try_lock().is_err());
    let trailing = poll();
    tokio::pin!(trailing);
    assert!(futures::poll!(&mut trailing).is_pending());
    drop(reading);
    remove.await;
    assert!(trailing.await.is_err());
    assert!(runtime.publication.try_lock()?.is_none());
    assert!(
        admin
            .create_provider_with_oauth_session(&id, oauth_provider_input(&gw).await?)
            .await
            .is_err()
    );
    assert!(admin.list_providers().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn due_suspension_cannot_refresh_invalid_credentials_before_oauth_binding()
-> anyhow::Result<()> {
    use futures::FutureExt;
    let (_dir, gw) = build_gateway().await?;
    let admin = gw.admin();
    let ready = async |provider_id| -> anyhow::Result<String> {
        let init = init_oauth_session_for(&gw, provider_id).await?;
        seed_ready_session(
            &admin,
            &init.session_id,
            CredentialBundle {
                access_token: Some(Uuid::new_v4().to_string()),
                expires_at: Some(FAR_FUTURE_RFC3339.into()),
                ..Default::default()
            },
        )
        .await?;
        Ok(init.session_id)
    };
    let provider = admin
        .create_provider_with_oauth_session(&ready(None).await?, oauth_provider_input(&gw).await?)
        .await?;
    let id = &provider.id;
    let old = gw.storage.oauth_credentials().get(id).await?.unwrap();
    let providers = gw.storage.providers();
    let expected = ProviderCredentialVersion {
        provider_revision: provider.revision,
        oauth_status_version: Some(old.status_version),
    };
    let keys = vec!["requests".to_owned()];
    providers.replace_guarded_allowance_keys(id, &keys).await?;
    let due = AllowanceSuspensionState {
        suspended: true,
        suspended_at: Some(PAST_RFC3339.into()),
        triggered_keys: keys.clone(),
        earliest_reset_at: Some(1),
        evidence_completed_at: 1,
    };
    assert!(
        providers
            .write_allowance_suspension(id, expected, &due, &keys)
            .await?
    );
    assert!(providers.mark_credential_invalid(id, expected).await?);
    let state = admin.provider_allowance_state();
    let _initial_notification = state.changed().now_or_never();
    // 会话不存在使组合操作停在两次写入之间，确定性地观察到期旧账号的调度条件。
    let result = admin
        .update_provider_with_oauth_session(
            id,
            UpdateProvider {
                vendor_options: Some(Default::default()),
                ..Default::default()
            },
            "missing",
        )
        .await?;
    let ProviderOAuthSave::Partial(saved) = result else {
        panic!("missing session must not bind")
    };
    assert!(saved.credential_invalid());
    assert_eq!(providers.allowance_suspension(id).await?, Some(due));
    assert!(
        state.changed().now_or_never().is_none(),
        "configuration alone woke the allowance scheduler"
    );
    let session = ready(Some(id.clone())).await?;
    let bound = admin.bind_provider_with_oauth_session(id, &session).await?;
    assert!(!bound.credential_invalid());
    assert_ne!(
        gw.storage
            .oauth_credentials()
            .get(id)
            .await?
            .unwrap()
            .connection_id,
        old.connection_id
    );
    assert!(state.changed().now_or_never().is_some());
    Ok(())
}

#[tokio::test]
async fn oauth_binding_rejects_another_provider_before_saving() -> anyhow::Result<()> {
    let (_dir, gw) = build_gateway().await?;
    let admin = gw.admin();
    let ready = async |provider_id: Option<String>| -> anyhow::Result<String> {
        let init = init_oauth_session_for(&gw, provider_id).await?;
        seed_ready_session(
            &admin,
            &init.session_id,
            CredentialBundle {
                access_token: Some(Uuid::new_v4().to_string()),
                expires_at: Some(FAR_FUTURE_RFC3339.into()),
                ..Default::default()
            },
        )
        .await?;
        Ok(init.session_id)
    };
    let original = admin
        .create_provider_with_oauth_session(&ready(None).await?, oauth_provider_input(&gw).await?)
        .await?;
    let old = gw
        .storage
        .oauth_credentials()
        .get(&original.id)
        .await?
        .unwrap();
    let other = admin
        .create_provider_with_oauth_session(&ready(None).await?, oauth_provider_input(&gw).await?)
        .await?;
    for session in [ready(None).await?, ready(Some(other.id.clone())).await?] {
        assert!(
            admin
                .bind_provider_with_oauth_session(&original.id, &session)
                .await
                .is_err()
        );
        assert!(
            admin
                .update_provider_with_oauth_session(
                    &original.id,
                    UpdateProvider {
                        name: Some("must not save".into()),
                        ..Default::default()
                    },
                    &session
                )
                .await
                .is_err()
        );
        assert!(admin.get_auth_session_record(&session).await?.is_some());
        assert_eq!(admin.get_provider(&original.id).await?.name, original.name);
        assert_eq!(
            gw.storage
                .oauth_credentials()
                .get(&original.id)
                .await?
                .unwrap()
                .connection_id,
            old.connection_id
        );
    }
    let session = ready(Some(original.id.clone())).await?;
    admin
        .bind_provider_with_oauth_session(&original.id, &session)
        .await?;
    assert!(admin.get_auth_session_record(&session).await?.is_none());
    assert_ne!(
        gw.storage
            .oauth_credentials()
            .get(&original.id)
            .await?
            .unwrap()
            .connection_id,
        old.connection_id
    );
    Ok(())
}

#[tokio::test]
async fn connected_copy_rejects_reauthorization_and_releases_cancelled_claim() -> anyhow::Result<()>
{
    let (_dir, gw) = build_gateway().await?;
    let admin = gw.admin();
    let ready = async |provider_id: Option<String>| -> anyhow::Result<String> {
        let init = init_oauth_session_for(&gw, provider_id).await?;
        seed_ready_session(
            &admin,
            &init.session_id,
            CredentialBundle {
                access_token: Some(Uuid::new_v4().to_string()),
                expires_at: Some(FAR_FUTURE_RFC3339.into()),
                ..Default::default()
            },
        )
        .await?;
        Ok(init.session_id)
    };
    let original = admin
        .create_provider_with_oauth_session(&ready(None).await?, oauth_provider_input(&gw).await?)
        .await?;
    let old = gw
        .storage
        .oauth_credentials()
        .get(&original.id)
        .await?
        .unwrap();
    let reauth = ready(Some(original.id.clone())).await?;
    let rejected = admin
        .connect_provider_copy(
            &original.id,
            Uuid::new_v4(),
            false,
            oauth_provider_input(&gw).await?,
            Some(&reauth),
        )
        .await
        .unwrap_err();
    assert!(rejected.to_string().contains("reauthorization session"));
    assert!(admin.get_auth_session_record(&reauth).await?.is_some());
    assert_eq!(admin.list_providers().await?.len(), 1);
    let fresh = ready(None).await?;
    let input = oauth_provider_input(&gw).await?;
    let runtime = admin
        .get_auth_session_record(&fresh)
        .await?
        .unwrap()
        .vendor_runtime
        .unwrap();
    let configuration = gw
        .vendor_plugins
        .configuration_guard("fixture.core-test")
        .await;
    {
        let save = admin.create_provider_with_oauth_session(&fresh, input.clone());
        tokio::pin!(save);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            std::future::poll_fn(|cx| {
                use std::future::Future;
                assert!(save.as_mut().poll(cx).is_pending());
                if runtime.publication.try_lock().is_err() {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            }),
        )
        .await?;
    }
    drop(configuration);
    assert!(runtime.publication.try_lock()?.is_some());
    let mut duplicate = input.clone();
    duplicate.name = Some(original.name.clone());
    assert!(
        admin
            .connect_provider_copy(&original.id, Uuid::new_v4(), true, duplicate, Some(&fresh))
            .await
            .is_err()
    );
    // 数据库已写入但响应未返回：丢弃 HTTP future，随后再模拟 COMMIT 确认丢失。
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, paused) = tokio::sync::oneshot::channel();
    crate::runtime::runtime_state_from_gateway(&gw, |state| {
        state.copies.lock().lose_ack = Some((entered, paused))
    });
    let request = Uuid::new_v4();
    let id = {
        let save =
            admin.connect_provider_copy(&original.id, request, true, input.clone(), Some(&fresh));
        tokio::pin!(save);
        tokio::select! {
            result=&mut save=>panic!("unexpected early commit response: {}",result.is_ok()),
            id=tokio::time::timeout(std::time::Duration::from_secs(10),observed)=>id??,
        }
    };
    assert!(
        admin
            .create_provider_with_oauth_session(&fresh, oauth_provider_input(&gw).await?)
            .await
            .is_err()
    );
    assert_eq!(gw.storage.providers().get(&id).await?.unwrap().id, id);
    release.send(()).unwrap();
    let (copy, published) = admin
        .connect_provider_copy(&original.id, request, true, input, Some(&fresh))
        .await?;
    assert!(published);
    assert_eq!(copy.id, id);
    assert_eq!(
        admin.provider_copy_status(&original.id, request).await?.id,
        id
    );
    assert!(
        admin
            .connect_provider_copy(
                &original.id,
                Uuid::new_v4(),
                false,
                oauth_provider_input(&gw).await?,
                Some(&fresh)
            )
            .await
            .is_err()
    );
    assert_eq!(admin.list_providers().await?.len(), 2);
    let new = gw.storage.oauth_credentials().get(&copy.id).await?.unwrap();
    assert!(old.access_token != new.access_token);
    assert!(
        gw.storage
            .oauth_credentials()
            .get(&original.id)
            .await?
            .unwrap()
            .access_token
            == old.access_token
    );
    assert!(admin.get_auth_session_record(&fresh).await?.is_none());
    Ok(())
}

async fn init_oauth_session(gw: &Gateway) -> anyhow::Result<AuthSessionInitData> {
    init_oauth_session_for(gw, None).await
}

async fn init_oauth_session_for(
    gw: &Gateway,
    provider_id: Option<String>,
) -> anyhow::Result<AuthSessionInitData> {
    gw.admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: "fixture.core-test".into(),
                channel: "oauth".into(),
                provider_id,
                base_url: FIXTURE_RUNTIME_URL.into(),
                protocol: None,
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: "http://localhost:1457/auth/callback".to_string(),
                listener_port: None,
                fallback_reason: None,
            },
        )
        .await
}

async fn build_gateway() -> anyhow::Result<(tempfile::TempDir, Gateway)> {
    let data_dir = tempfile::tempdir()?;
    let config = GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let gw = Gateway::from_storage(
        config,
        std::sync::Arc::new(stravia_core::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )),
    )
    .await?;
    stravia_core::plugin::test_support::install_test_fixture_vendor(&gw, "management-core-test")
        .await?;
    Ok((data_dir, gw))
}

async fn oauth_provider_input(gw: &Gateway) -> anyhow::Result<CreateProvider> {
    let catalog = gw.admin().catalog_choices().await;
    let provider = catalog
        .providers
        .iter()
        .find(|provider| provider.id == "fixture.core-test")
        .ok_or_else(|| anyhow::anyhow!("Fixture provider missing from Catalog choices"))?;
    let channel = provider
        .channels
        .iter()
        .find(|channel| channel.id == "oauth")
        .ok_or_else(|| anyhow::anyhow!("OAuth channel missing from fixture provider"))?;
    Ok(CreateProvider {
        name: Some(format!("oauth-provider-{}", Uuid::new_v4())),
        source: ProviderSourceInput::Catalog {
            provider_id: provider.id.clone(),
            channel_id: channel.id.clone(),
            fingerprint: channel.fingerprint.clone(),
            base_url_override: None,
        },
        credential: ProviderCredentialInput::None,
        vendor_options: serde_json::Map::new(),
        rpm_limit: None,
        proxy_mode: "none".into(),
    })
}

async fn seed_ready_session(
    admin: &AdminService,
    session_id: &str,
    bundle: CredentialBundle,
) -> anyhow::Result<()> {
    admin
        .update_auth_session_record(
            session_id,
            UpdateAuthSession {
                status: Some(AuthSessionStatus::Ready.as_str().to_string()),
                result_json: Some(serde_json::to_string(&bundle)?),
                expires_at: bundle.expires_at.clone(),
                last_error: Some(String::new()),
                ..Default::default()
            },
        )
        .await?;
    let session = admin
        .get_auth_session_record(session_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("seeded auth session disappeared"))?;
    let runtime = session
        .vendor_runtime
        .ok_or_else(|| anyhow::anyhow!("seeded auth runtime is unavailable"))?;
    let (_, operation, _) = admin.gw.vendor_plugins.acquire(&session.driver_key)?;
    let publication = operation.publication_fence(
        runtime.cancellation.clone(),
        stravia_runtime_contract::Deadline::fixed(
            std::time::Instant::now() + std::time::Duration::from_secs(10 * 60),
        ),
    );
    drop(operation);
    *runtime.publication.lock().await = Some(publication);
    Ok(())
}
