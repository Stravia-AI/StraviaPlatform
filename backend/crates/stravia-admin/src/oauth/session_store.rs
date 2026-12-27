use super::*;

fn validate_auth_browser_url(value: &str) -> anyhow::Result<()> {
    let url = url::Url::parse(value)
        .map_err(|_| anyhow::anyhow!("vendor authorization URL is invalid"))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "vendor authorization URL must be an absolute HTTP(S) URL without credentials"
    );
    Ok(())
}

/// 插件替换的 state 会原样进入授权 URL 与回调比对；限定为 URL 非保留字符，
/// 使查询参数编解码前后保持一致。
fn validate_vendor_state(value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        (1..=256).contains(&value.len())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric()
                    || matches!(byte, b'-' | b'.' | b'_' | b'~')),
        "vendor authorization state is invalid"
    );
    Ok(())
}

impl AdminService {
    pub(super) async fn create_auth_session_record(
        &self,
        candidate: AuthSessionCandidate,
        auth_descriptor: stravia_vendor_sdk::AuthDescriptor,
        state: String,
        response: Option<stravia_vendor_sdk::AuthResponse>,
        scope: stravia_core::plugin::VendorSessionScope,
        options: OAuthSessionStartOptions,
    ) -> anyhow::Result<AuthSession> {
        // Authentication sessions are process-local. The captured component,
        // private state, and cancellation token remain isolated to this session.
        if !self.gw.config.config_poll_interval.is_zero() {
            tracing::debug!(
                "creating oauth session in multi-replica mode \
                 — ensure the callback reaches this replica (session affinity required)"
            );
        }
        let (auth_url, user_code, verification_uri, interval_seconds, vendor_state) = match response
        {
            Some(stravia_vendor_sdk::AuthResponse::Authorization {
                url,
                user_code,
                verification_uri,
                interval_seconds,
                state,
            }) => (
                Some(url),
                user_code,
                verification_uri,
                interval_seconds,
                state,
            ),
            None if auth_descriptor.flow == stravia_vendor_sdk::AuthFlow::Manual => {
                (None, None, None, None, None)
            }
            _ => anyhow::bail!("vendor auth start did not return an authorization response"),
        };
        if let Some(value) = vendor_state.as_deref() {
            validate_vendor_state(value)?;
        }
        let state = vendor_state.unwrap_or(state);
        if let Some(value) = auth_url.as_deref() {
            validate_auth_browser_url(value)?;
        }
        if let Some(value) = verification_uri.as_deref() {
            validate_auth_browser_url(value)?;
        }

        let now = Utc::now();
        let scheme = match auth_descriptor.flow {
            stravia_vendor_sdk::AuthFlow::AuthorizationCode => AuthScheme::OAuthAuthCodePkce,
            stravia_vendor_sdk::AuthFlow::DeviceCode => AuthScheme::OAuthDeviceCode,
            stravia_vendor_sdk::AuthFlow::Manual => AuthScheme::SetupToken,
        };
        let listener_state = if auth_descriptor.flow
            != stravia_vendor_sdk::AuthFlow::AuthorizationCode
            || auth_descriptor.callback.is_none()
        {
            "not_required".to_string()
        } else if options.callback_mode == OAuthCallbackMode::Auto {
            "listening".to_string()
        } else {
            "not_started".to_string()
        };
        let verification_uri = verification_uri.or_else(|| auth_url.clone());
        let session = AuthSession {
            callback_mode: options.callback_mode,
            listener_state,
            listener_port: options.listener_port,
            redirect_uri: options.redirect_uri,
            fallback_reason: options.fallback_reason,
            id: stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::OAU,
            ),
            provider_id: candidate.provider_id.clone(),
            driver_key: candidate.vendor_id,
            channel: candidate.channel,
            auth_descriptor,
            choice: None,
            scheme: scheme.as_str().to_string(),
            status: AuthSessionStatus::Pending.as_str().to_string(),
            proxy_mode: candidate.proxy_mode,
            user_code,
            verification_uri,
            verification_uri_complete: auth_url,
            state_json: Some(serde_json::json!({ "state": state }).to_string()),
            context_json: None,
            result_json: None,
            expires_at: Some((now + chrono::Duration::minutes(10)).to_rfc3339()),
            poll_interval_seconds: interval_seconds
                .map(|seconds| i32::try_from(seconds).unwrap_or(i32::MAX)),
            last_error: None,
            error_code: None,
            created_at: now.to_rfc3339(),
            updated_at: now.to_rfc3339(),
            vendor_runtime: Some(std::sync::Arc::new(
                stravia_core::auth::types::VendorAuthSessionRuntime {
                    scope: std::sync::Arc::new(scope),
                    cancellation: stravia_runtime_contract::CancellationToken::new(),
                    publication: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
                },
            )),
        };
        self.gw
            .auth_sessions
            .write()
            .await
            .insert(session.id.clone(), session.clone());
        Ok(session)
    }

    pub(super) async fn create_ready_auth_session_record(
        &self,
        candidate: AuthSessionCandidate,
        auth_descriptor: stravia_vendor_sdk::AuthDescriptor,
        bundle: CredentialBundle,
        scope: stravia_core::plugin::VendorSessionScope,
        cancellation: stravia_runtime_contract::CancellationToken,
        publication: stravia_core::plugin::VendorPublicationFence,
    ) -> anyhow::Result<AuthSession> {
        if !self.gw.config.config_poll_interval.is_zero() {
            tracing::debug!(
                "creating oauth session in multi-replica mode \
                 — ensure the callback reaches this replica (session affinity required)"
            );
        }
        let now = Utc::now();
        let scheme = match auth_descriptor.flow {
            stravia_vendor_sdk::AuthFlow::AuthorizationCode => AuthScheme::OAuthAuthCodePkce,
            stravia_vendor_sdk::AuthFlow::DeviceCode => AuthScheme::OAuthDeviceCode,
            stravia_vendor_sdk::AuthFlow::Manual => AuthScheme::SetupToken,
        };
        let session = AuthSession {
            callback_mode: OAuthCallbackMode::Manual,
            listener_state: "not_required".to_string(),
            listener_port: None,
            redirect_uri: String::new(),
            fallback_reason: None,
            id: stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::OAU,
            ),
            provider_id: candidate.provider_id,
            driver_key: candidate.vendor_id,
            channel: candidate.channel,
            auth_descriptor,
            choice: None,
            scheme: scheme.as_str().to_string(),
            status: AuthSessionStatus::Ready.as_str().to_string(),
            proxy_mode: candidate.proxy_mode,
            user_code: None,
            verification_uri: None,
            verification_uri_complete: None,
            state_json: None,
            context_json: None,
            result_json: Some(serde_json::to_string(&bundle)?),
            expires_at: Some((now + chrono::Duration::minutes(10)).to_rfc3339()),
            poll_interval_seconds: None,
            last_error: None,
            error_code: None,
            created_at: now.to_rfc3339(),
            updated_at: now.to_rfc3339(),
            vendor_runtime: Some(std::sync::Arc::new(
                stravia_core::auth::types::VendorAuthSessionRuntime {
                    scope: std::sync::Arc::new(scope),
                    cancellation,
                    publication: std::sync::Arc::new(tokio::sync::Mutex::new(Some(publication))),
                },
            )),
        };
        self.gw
            .auth_sessions
            .write()
            .await
            .insert(session.id.clone(), session.clone());
        Ok(session)
    }

    pub(crate) async fn get_auth_session_record(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<AuthSession>> {
        Ok(self.gw.auth_sessions.read().await.get(id).cloned())
    }

    pub(crate) async fn claim_pending_auth_session(&self, id: &str) -> anyhow::Result<AuthSession> {
        let mut sessions = self.gw.auth_sessions.write().await;
        let expired = sessions
            .get(id)
            .is_some_and(|session| is_expired_at(session.expires_at.as_deref()));
        if expired {
            let removed = sessions.remove(id);
            drop(sessions);
            if let Some(runtime) = removed.and_then(|session| session.vendor_runtime) {
                runtime.cancellation.cancel();
            }
            return Err(AdminErrorKind::Invalid.error(
                "AUTH_SESSION_EXPIRED",
                "auth session expired",
                serde_json::json!({}),
            ));
        }

        let session = sessions.get_mut(id).ok_or_else(|| {
            anyhow::Error::new(
                crate::AdminErrorKind::NotFound.plain(format!("auth session not found: {id}")),
            )
        })?;
        match session.status.as_str() {
            "pending" => {
                session.status = AuthSessionStatus::Exchanging.as_str().to_string();
                session.updated_at = now_rfc3339();
                Ok(session.clone())
            }
            "exchanging" => Err(AdminErrorKind::Invalid.error(
                "AUTH_COMPLETION_IN_PROGRESS",
                "OAuth completion is already in progress",
                serde_json::json!({}),
            )),
            "ready" => Ok(session.clone()),
            "error" | "cancelled" => Err(AdminErrorKind::Invalid.error(
                "AUTH_SESSION_TERMINAL",
                session
                    .last_error
                    .as_deref()
                    .filter(|message| !message.trim().is_empty())
                    .unwrap_or("auth session cannot be completed"),
                serde_json::json!({}),
            )),

            _ => Err(AdminErrorKind::Invalid.error(
                "AUTH_SESSION_INVALID_STATE",
                "auth session has an invalid state",
                serde_json::json!({}),
            )),
        }
    }
    pub(super) async fn offer_auth_choice(
        &self,
        id: &str,
        choice: stravia_vendor_sdk::guest::AuthChoice,
    ) -> anyhow::Result<AuthSessionStatusData> {
        let mut values = std::collections::BTreeSet::new();
        anyhow::ensure!(
            (1..=256).contains(&choice.options.len())
                && choice.options.iter().all(|option| {
                    (1..=256).contains(&option.value.len())
                        && option.value.bytes().all(|b| b.is_ascii_graphic())
                        && values.insert(&option.value)
                }),
            "vendor returned invalid authorization options"
        );
        let mut sessions = self.gw.auth_sessions.write().await;
        let session = sessions.get_mut(id).ok_or_else(|| {
            anyhow::Error::new(crate::AdminErrorKind::NotFound.plain("auth session not found"))
        })?;
        anyhow::ensure!(
            session.status == AuthSessionStatus::Exchanging.as_str(),
            "authorization session changed"
        );
        session.choice = Some(Box::new(choice));
        session.status = AuthSessionStatus::Pending.as_str().to_string();
        session.last_error = None;
        session.error_code = None;
        session.user_code = None;
        session.verification_uri = None;
        session.verification_uri_complete = None;
        session.updated_at = now_rfc3339();
        Ok(build_auth_session_pending_data(session))
    }

    pub(super) async fn finish_claimed_auth_session(
        &self,
        id: &str,
        bundle: &CredentialBundle,
    ) -> anyhow::Result<AuthSession> {
        let mut sessions = self.gw.auth_sessions.write().await;
        let session = sessions.get_mut(id).ok_or_else(|| {
            anyhow::Error::new(
                crate::AdminErrorKind::NotFound.plain(format!("auth session not found: {id}")),
            )
        })?;
        if session.status != AuthSessionStatus::Exchanging.as_str() {
            return Err(AdminErrorKind::Invalid.error(
                "AUTH_SESSION_REPLACED",
                "OAuth session changed while completion was in progress",
                serde_json::json!({}),
            ));
        }
        session.status = AuthSessionStatus::Ready.as_str().to_string();
        session.choice = None;
        session.result_json = Some(serde_json::to_string(bundle)?);
        session.last_error = None;
        session.error_code = None;
        session.listener_state = "stopped".to_string();
        session.updated_at = now_rfc3339();
        Ok(session.clone())
    }

    pub(super) async fn fail_claimed_auth_session(
        &self,
        id: &str,
        terminal: bool,
        code: &str,
        message: &str,
    ) -> anyhow::Result<()> {
        let mut sessions = self.gw.auth_sessions.write().await;
        let session = sessions.get_mut(id).ok_or_else(|| {
            anyhow::Error::new(
                crate::AdminErrorKind::NotFound.plain(format!("auth session not found: {id}")),
            )
        })?;
        if session.status != AuthSessionStatus::Exchanging.as_str() {
            return Err(AdminErrorKind::Invalid.error(
                "AUTH_SESSION_REPLACED",
                "OAuth session changed while completion was in progress",
                serde_json::json!({}),
            ));
        }
        session.status = if terminal {
            AuthSessionStatus::Error.as_str().to_string()
        } else {
            AuthSessionStatus::Pending.as_str().to_string()
        };
        session.error_code = Some(code.to_string());
        session.last_error = Some(message.to_string());
        let runtime = terminal.then(|| session.vendor_runtime.clone()).flatten();
        if terminal {
            session.listener_state = "stopped".to_string();
        }
        session.updated_at = now_rfc3339();
        drop(sessions);
        if let Some(runtime) = runtime {
            runtime.cancellation.cancel();
        }
        Ok(())
    }

    /// 保留会话直到事务提交。独占原 publication 的守卫在 future 被取消时自动释放，
    /// 不用通过异步 Drop 重新插入（否则可能复活已被用户主动取消的会话）。
    pub(super) async fn claim_new_connection_session(
        &self,
        id: &str,
    ) -> anyhow::Result<(
        AuthSession,
        tokio::sync::OwnedMutexGuard<Option<stravia_core::plugin::VendorPublicationFence>>,
    )> {
        let sessions = self.gw.auth_sessions.read().await;
        let session = sessions
            .get(id)
            .with_context(|| crate::AdminErrorKind::NotFound.plain("auth session not found"))?;
        anyhow::ensure!(
            session.provider_id.is_none(),
            "reauthorization session cannot create a new provider"
        );
        anyhow::ensure!(
            session
                .status
                .eq_ignore_ascii_case(AuthSessionStatus::Ready.as_str()),
            "auth session is not ready"
        );
        let runtime = session
            .vendor_runtime
            .as_ref()
            .context("authentication session runtime is unavailable")?;
        let guard = runtime
            .publication
            .clone()
            .try_lock_owned()
            .context("auth session is in use")?;
        anyhow::ensure!(
            guard.is_some(),
            "authentication session publication is unavailable"
        );
        Ok((session.clone(), guard))
    }

    pub(crate) async fn take_ready_auth_session_record(
        &self,
        id: &str,
    ) -> anyhow::Result<AuthSession> {
        let mut sessions = self.gw.auth_sessions.write().await;
        if let Some(runtime) = sessions.get(id).and_then(|s| s.vendor_runtime.as_ref()) {
            let guard = runtime
                .publication
                .try_lock()
                .context("auth session is in use")?;
            anyhow::ensure!(
                guard.is_some(),
                "authentication session publication is unavailable"
            );
        }
        let session = sessions
            .remove(id)
            .with_context(|| crate::AdminErrorKind::NotFound.plain("auth session not found"))?;
        if !session
            .status
            .eq_ignore_ascii_case(AuthSessionStatus::Ready.as_str())
        {
            sessions.insert(id.to_string(), session);
            anyhow::bail!("auth session is not ready");
        }
        Ok(session)
    }

    pub(crate) async fn update_auth_session_record(
        &self,
        id: &str,
        input: UpdateAuthSession,
    ) -> anyhow::Result<AuthSession> {
        let mut sessions = self.gw.auth_sessions.write().await;
        let current = sessions.get_mut(id).ok_or_else(|| {
            anyhow::Error::new(
                crate::AdminErrorKind::NotFound.plain(format!("auth session not found: {id}")),
            )
        })?;
        if let Some(value) = input.verification_uri.as_deref() {
            validate_auth_browser_url(value)?;
        }
        if let Some(value) = input.verification_uri_complete.as_deref() {
            validate_auth_browser_url(value)?;
        }

        if let Some(value) = input.status {
            current.status = value;
        }
        if let Some(value) = input.user_code {
            current.user_code = Some(value);
        }
        if let Some(value) = input.proxy_mode {
            current.proxy_mode = value;
        }
        if let Some(value) = input.verification_uri {
            current.verification_uri = Some(value);
        }
        if let Some(value) = input.verification_uri_complete {
            current.verification_uri_complete = Some(value);
        }
        if let Some(value) = input.state_json {
            current.state_json = Some(value);
        }
        if let Some(value) = input.context_json {
            current.context_json = Some(value);
        }
        if let Some(value) = input.result_json {
            current.result_json = Some(value);
        }
        if let Some(value) = input.expires_at {
            current.expires_at = Some(value);
        }
        if let Some(value) = input.poll_interval_seconds {
            current.poll_interval_seconds = Some(value);
        }
        if let Some(value) = input.last_error {
            current.last_error = Some(value);
        }
        if let Some(value) = input.error_code {
            current.error_code = Some(value);
        }
        current.updated_at = now_rfc3339();
        Ok(current.clone())
    }

    pub(super) async fn delete_auth_session_record(&self, id: &str) -> anyhow::Result<()> {
        if let Some(session) = self.gw.auth_sessions.write().await.remove(id)
            && let Some(runtime) = session.vendor_runtime
        {
            runtime.cancellation.cancel();
        }
        Ok(())
    }

    pub(crate) async fn restore_auth_session_record(
        &self,
        mut session: AuthSession,
    ) -> anyhow::Result<()> {
        session.updated_at = now_rfc3339();
        self.gw
            .auth_sessions
            .write()
            .await
            .insert(session.id.clone(), session);
        Ok(())
    }
    pub(crate) async fn cleanup_auth_sessions(&self) -> anyhow::Result<usize> {
        let mut sessions = self.gw.auth_sessions.write().await;
        let expired: Vec<_> = sessions
            .iter()
            .filter(|(_, session)| is_expired_at(session.expires_at.as_deref()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            if let Some(session) = sessions.remove(id)
                && let Some(runtime) = session.vendor_runtime
            {
                runtime.cancellation.cancel();
            }
        }
        Ok(expired.len())
    }
}

#[cfg(test)]
mod tests {
    use crate::GatewayAdminExt;
    use stravia_core::Gateway;
    use stravia_core::auth::{AuthSessionCandidate, OAuthCallbackMode, OAuthSessionStartOptions};
    use stravia_core::config::GatewayConfig;

    const REDIRECT_URI: &str = "http://localhost:1457/auth/callback";

    async fn oauth_fixture_gateway() -> anyhow::Result<(tempfile::TempDir, Gateway)> {
        let data_dir = tempfile::tempdir()?;
        let gw = Gateway::from_storage(
            GatewayConfig {
                data_dir: data_dir.path().to_path_buf(),
                ..Default::default()
            },
            std::sync::Arc::new(stravia_core::storage::MemoryStorage::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )),
        )
        .await?;
        stravia_core::plugin::test_support::install_test_fixture_vendor(
            &gw,
            "management-core-test",
        )
        .await?;
        Ok((data_dir, gw))
    }

    async fn record_start(
        gw: &Gateway,
        url: &str,
        vendor_state: Option<&str>,
    ) -> anyhow::Result<stravia_core::auth::AuthSession> {
        let admin = gw.admin();
        let candidate = AuthSessionCandidate {
            vendor_id: "fixture.core-test".into(),
            channel: "oauth".into(),
            provider_id: None,
            base_url: "https://fixture.example/oauth".into(),
            protocol: None,
            options: Default::default(),
            credentials: Default::default(),
            proxy_mode: "none".into(),
        };
        let (provider, auth_descriptor) =
            admin.provider_auth_candidate_snapshot(&candidate).await?;
        let scope = gw.create_vendor_session_scope(
            &candidate.vendor_id,
            candidate.provider_id.as_deref(),
            provider,
        )?;
        admin
            .create_auth_session_record(
                candidate,
                auth_descriptor,
                "host-state".into(),
                Some(stravia_vendor_sdk::AuthResponse::Authorization {
                    url: url.into(),
                    user_code: None,
                    verification_uri: Some("https://auth.openai.com".into()),
                    interval_seconds: None,
                    state: vendor_state.map(str::to_owned),
                }),
                scope,
                OAuthSessionStartOptions {
                    callback_mode: OAuthCallbackMode::Manual,
                    redirect_uri: REDIRECT_URI.into(),
                    listener_port: None,
                    fallback_reason: None,
                },
            )
            .await
    }

    fn callback_error(
        session: &stravia_core::auth::AuthSession,
        state: &str,
    ) -> Option<&'static str> {
        super::super::validate_auth_callback(
            session,
            &format!("{REDIRECT_URI}?code=c&state={state}"),
        )
        .err()
        .map(|(code, _, _)| code)
    }

    #[test]
    fn oauth_diagnostics_require_consistent_http_and_grant_facts() {
        use stravia_vendor_sdk::{ErrorKind, guest::auth_failure as code};
        let classify = |kind, status, message: &str| {
            super::super::classify_auth_execution_error(
                &stravia_vendor_runtime::RuntimeError::from_guest(
                    kind,
                    message.into(),
                    Some(status),
                )
                .into(),
            )
        };
        assert_eq!(
            classify(ErrorKind::upstream_unknown(), 503, code::SERVICE_DISABLED),
            ("AUTH_EXCHANGE_RETRYABLE", false)
        );
        assert_eq!(
            classify(ErrorKind::Auth, 403, code::SERVICE_DISABLED),
            ("AUTH_EXCHANGE_REJECTED", true)
        );
        assert_eq!(
            classify(ErrorKind::Auth, 401, code::PROFILE),
            (code::PROFILE, true)
        );
        assert_eq!(
            classify(ErrorKind::upstream_unknown(), 401, code::PROFILE),
            (code::PROFILE, false)
        );
    }

    #[tokio::test]
    async fn guest_script_authorization_url_is_not_stored() -> anyhow::Result<()> {
        let (_data_dir, gw) = oauth_fixture_gateway().await?;
        let error = record_start(&gw, "javascript:alert('session-secret')", None)
            .await
            .expect_err("guest script URL should be rejected");

        assert!(!error.to_string().contains("session-secret"));
        assert!(gw.auth_sessions.read().await.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn callback_state_follows_vendor_override_or_host_proposal() -> anyhow::Result<()> {
        let (_data_dir, gw) = oauth_fixture_gateway().await?;
        let vendor_state = "0123456789abcdef0123456789abcdef";

        let overridden =
            record_start(&gw, "https://auth.openai.com/authorize", Some(vendor_state)).await?;
        assert_eq!(callback_error(&overridden, vendor_state), None);
        assert_eq!(
            callback_error(&overridden, "host-state"),
            Some("AUTH_CALLBACK_STATE_MISMATCH")
        );

        // 旧版插件不返回 state：继续使用宿主提议的值。
        let legacy = record_start(&gw, "https://auth.openai.com/authorize", None).await?;
        assert_eq!(callback_error(&legacy, "host-state"), None);
        assert_eq!(
            callback_error(&legacy, vendor_state),
            Some("AUTH_CALLBACK_STATE_MISMATCH")
        );
        Ok(())
    }

    #[tokio::test]
    async fn vendor_state_outside_url_unreserved_set_is_rejected() -> anyhow::Result<()> {
        let (_data_dir, gw) = oauth_fixture_gateway().await?;
        let oversized = "a".repeat(257);
        for state in ["", "has space", "a&b=c", oversized.as_str()] {
            record_start(&gw, "https://auth.openai.com/authorize", Some(state))
                .await
                .expect_err("invalid vendor state should be rejected");
        }
        assert!(gw.auth_sessions.read().await.is_empty());
        Ok(())
    }
}
