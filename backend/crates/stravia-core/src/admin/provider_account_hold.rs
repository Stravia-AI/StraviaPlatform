use serde::{Deserialize, Serialize};

use stravia_vendor_sdk::ConnectionCheckVerification;

use super::AdminService;
use super::provider_allowance::ProviderAllowanceErrorCategory;
use super::provider_connection::probe_saved_connection;
use crate::db::models::{ProviderAccountHold, ProviderConnectionCheckResult};

const MAX_ACCOUNT_HOLD_URL_LEN: usize = 4096;

/// Validate an upstream-supplied verification/appeal/help URL before storing
/// or returning it to clients: absolute `http(s)` only, no embedded userinfo,
/// no ASCII control characters, and bounded length.
pub(crate) fn validate_account_hold_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ACCOUNT_HOLD_URL_LEN
        || trimmed.bytes().any(|byte| byte <= 0x1f || byte == 0x7f)
    {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(parsed.into())
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProviderAccountHoldResumeInput {
    /// `true`: manual reset — clear the account hold immediately without probing
    /// upstream, advancing `cleared_at_micros` so stale in-flight failures
    /// cannot resurrect it.
    /// `false`: verify-and-resume — probe upstream first (allowance refresh if
    /// supported, otherwise saved connection check) and clear only on confirmed
    /// recovery.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAccountHoldResumeStatus {
    Resumed,
    StillHeld,
    NotHeld,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAccountHoldResumeResult {
    pub provider_id: String,
    pub status: ProviderAccountHoldResumeStatus,
    pub forced: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_hold: Option<ProviderAccountHold>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl AdminService {
    pub async fn get_provider_account_hold(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Option<ProviderAccountHold>> {
        Ok(self
            .gw
            .storage
            .providers()
            .account_hold(provider_id)
            .await?
            .and_then(|state| state.hold()))
    }

    pub async fn list_provider_account_holds(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<std::collections::HashMap<String, ProviderAccountHold>> {
        Ok(self
            .gw
            .storage
            .providers()
            .list_account_holds(provider_ids)
            .await?
            .into_iter()
            .filter_map(|(id, state)| state.hold().map(|h| (id, h)))
            .collect())
    }

    /// ADR-0111: Resume a held provider either via upstream verification probe
    /// (`force = false`) or explicit administrator manual reset (`force = true`).
    /// Returns `Ok(None)` when the provider does not exist.
    pub async fn resume_provider_account_hold(
        &self,
        provider_id: &str,
        force: bool,
    ) -> anyhow::Result<Option<ProviderAccountHoldResumeResult>> {
        let Some(provider) = self.gw.storage.providers().get(provider_id).await? else {
            return Ok(None);
        };

        if force {
            let was_held = self.gw.clear_provider_account_hold(provider_id).await?;
            self.clear_cached_provider_allowance(provider_id).await;
            return Ok(Some(ProviderAccountHoldResumeResult {
                provider_id: provider.id,
                status: if was_held {
                    ProviderAccountHoldResumeStatus::Resumed
                } else {
                    ProviderAccountHoldResumeStatus::NotHeld
                },
                forced: true,
                probe: None,
                account_hold: None,
                message: None,
            }));
        }

        let current_hold = self.get_provider_account_hold(provider_id).await?;
        if current_hold.is_none() {
            return Ok(Some(ProviderAccountHoldResumeResult {
                provider_id: provider.id,
                status: ProviderAccountHoldResumeStatus::NotHeld,
                forced: false,
                probe: None,
                account_hold: None,
                message: None,
            }));
        }

        if self.supports_provider_allowance(&provider) {
            let probe = self.probe_provider_allowance(provider_id).await?;
            let remaining_hold = self.get_provider_account_hold(provider_id).await?;
            return Ok(Some(if let Some(mut hold) = remaining_hold {
                let (fresh_links, error) = probe
                    .map(|probe| (probe.fresh_links, probe.snapshot.error))
                    .unwrap_or_default();
                // The stored hold supplies status and metadata, not this probe's links.
                (hold.action_url, hold.learn_more_url) = fresh_links.unwrap_or_default();
                ProviderAccountHoldResumeResult {
                    provider_id: provider.id,
                    status: ProviderAccountHoldResumeStatus::StillHeld,
                    forced: false,
                    probe: Some("allowance".into()),
                    account_hold: Some(hold),
                    // Ordinary verification-required errors are already represented
                    // by `status: still_held` + `account_hold.reason`; only surface
                    // diagnostic probe failures (timeout, disabled, etc.) as message.
                    message: error
                        .filter(|error| {
                            error.category != ProviderAllowanceErrorCategory::VerificationRequired
                        })
                        .map(|error| error.message),
                }
            } else {
                ProviderAccountHoldResumeResult {
                    provider_id: provider.id,
                    status: ProviderAccountHoldResumeStatus::Resumed,
                    forced: false,
                    probe: Some("allowance".into()),
                    account_hold: None,
                    message: None,
                }
            }));
        }

        let (check, signal) = probe_saved_connection(self, provider_id).await?;
        let Some(mut hold) = self.get_provider_account_hold(provider_id).await? else {
            return Ok(Some(ProviderAccountHoldResumeResult {
                provider_id: provider.id,
                status: ProviderAccountHoldResumeStatus::Resumed,
                forced: false,
                probe: Some("connection_check".into()),
                account_hold: None,
                message: None,
            }));
        };
        (hold.action_url, hold.learn_more_url) = signal
            .map(|signal| {
                (
                    signal
                        .action_url
                        .as_deref()
                        .and_then(validate_account_hold_url),
                    signal
                        .learn_more_url
                        .as_deref()
                        .and_then(validate_account_hold_url),
                )
            })
            .unwrap_or_default();

        let message = match check {
            ProviderConnectionCheckResult::Passed {
                verified: ConnectionCheckVerification::Endpoint,
                ..
            } => Some(
                "Endpoint responded, but credentials were not verified; use manual reset if you have already resolved the account restriction."
                    .into(),
            ),
            ProviderConnectionCheckResult::Unsupported { .. } => Some(
                "This provider does not support automated recovery probing; use manual reset after resolving the account restriction."
                    .into(),
            ),
            ProviderConnectionCheckResult::Failed { code, .. } => Some(format!(
                "Upstream probe failed ({code}); account remains held."
            )),
            ProviderConnectionCheckResult::Passed { .. } => None,
        };
        Ok(Some(ProviderAccountHoldResumeResult {
            provider_id: provider.id,
            status: ProviderAccountHoldResumeStatus::StillHeld,
            forced: false,
            probe: Some("connection_check".into()),
            account_hold: Some(hold),
            message,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::{
        CreateProviderRecord, ProviderAccountHoldEvidence, ProviderCredentialVersion,
        UpdateProvider, UpsertOAuthCredential,
    };
    use crate::storage::traits::ProviderConnectionCheckWrite;
    use stravia_vendor_sdk::AccountHoldReason;

    async fn sqlite_gateway() -> anyhow::Result<(tempfile::TempDir, crate::Gateway)> {
        let dir = tempfile::tempdir()?;
        let config = crate::config::GatewayConfig {
            data_dir: dir.path().to_path_buf(),
            allowance_background_refresh: false,
            ..Default::default()
        };
        let gw = crate::Gateway::new(config).await?;
        Ok((dir, gw))
    }

    async fn seed_provider(
        gw: &crate::Gateway,
        name: &str,
        auth_mode: &str,
        vendor: Option<&str>,
    ) -> anyhow::Result<crate::db::models::Provider> {
        gw.storage
            .providers()
            .create(CreateProviderRecord {
                name: name.into(),
                vendor: vendor.map(str::to_owned),
                protocol: "google-gemini".into(),
                base_url: "https://cloudcode-pa.googleapis.com".into(),
                preset_key: Some("antigravity".into()),
                channel: Some("default".into()),
                models_source: None,
                static_models: None,
                api_key: if auth_mode == "apikey" {
                    "sk-test".into()
                } else {
                    String::new()
                },
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: auth_mode.into(),
                proxy_mode: "none".into(),
            })
            .await
    }

    #[test]
    fn validate_account_hold_url_rejects_unsafe_or_control_char_urls() {
        assert_eq!(
            validate_account_hold_url("  https://accounts.google.com/verify?plt=1  ").as_deref(),
            Some("https://accounts.google.com/verify?plt=1")
        );
        for invalid in [
            "",
            "   ",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://user:pass@evil.example/x",
            "https://user@evil.example/x",
            "https://accounts.google.com/verify\nmalicious",
            "https://accounts.google.com/verify\tmalicious",
            &format!("https://accounts.google.com/{}", "a".repeat(4096)),
        ] {
            assert_eq!(validate_account_hold_url(invalid), None, "{invalid:?}");
        }
    }

    #[tokio::test]
    async fn resume_account_hold_omits_links_without_connection_evidence() -> anyhow::Result<()> {
        let (_dir, gw) = sqlite_gateway().await?;
        let provider = seed_provider(&gw, "missing-vendor", "apikey", None).await?;
        assert!(
            gw.record_provider_account_hold(
                &provider.id,
                ProviderAccountHoldEvidence {
                    provider_revision: provider.revision,
                    oauth_connection_id: None,
                    started_at_micros: chrono::Utc::now().timestamp_micros(),
                    reason: AccountHoldReason::VerificationRequired,
                    source_operation: "infer".into(),
                    account_label: None,
                    action_url: Some("https://accounts.google.com/verify?token=old".into()),
                    learn_more_url: Some("https://support.google.com/old".into()),
                },
            )
            .await
        );

        let admin = gw.admin();
        let stored_hold = admin.get_provider_account_hold(&provider.id).await?;
        let result = admin
            .resume_provider_account_hold(&provider.id, false)
            .await?
            .expect("provider exists");
        assert_eq!(result.status, ProviderAccountHoldResumeStatus::StillHeld);
        assert_eq!(result.probe.as_deref(), Some("connection_check"));
        let hold = result.account_hold.expect("still held");
        assert_eq!(hold.action_url, None);
        assert_eq!(hold.learn_more_url, None);
        assert_eq!(
            admin.get_provider_account_hold(&provider.id).await?,
            stored_hold
        );
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_account_hold_cas_manual_reset_and_stale_rejection() -> anyhow::Result<()> {
        let (_dir, gw) = sqlite_gateway().await?;
        let provider = seed_provider(&gw, "ag-cas", "oauth", Some("antigravity")).await?;
        let oauth = gw
            .storage
            .oauth_credentials()
            .upsert(
                &provider.id,
                UpsertOAuthCredential {
                    driver_key: "antigravity".into(),
                    scheme: "oauth".into(),
                    access_token: "tok-1".into(),
                    refresh_token: Some("rt-1".into()),
                    ..Default::default()
                },
            )
            .await?;

        let t1 = chrono::Utc::now().timestamp_micros();
        // Record hold with valid + invalid URL (unsafe URL must be stripped by host).
        let recorded = gw
            .record_provider_account_hold(
                &provider.id,
                ProviderAccountHoldEvidence {
                    provider_revision: provider.revision,
                    oauth_connection_id: Some(oauth.connection_id.clone()),
                    started_at_micros: t1,
                    reason: AccountHoldReason::VerificationRequired,
                    source_operation: "infer".into(),
                    account_label: Some("user@example.com".into()),
                    action_url: Some("https://accounts.google.com/signin/continue?plt=1".into()),
                    learn_more_url: Some("https://user:pass@evil.example/x".into()),
                },
            )
            .await;
        assert!(recorded);

        let held_ids = gw.storage.providers().account_held_provider_ids().await?;
        assert!(held_ids.contains(&provider.id));
        let hold = gw
            .admin()
            .get_provider_account_hold(&provider.id)
            .await?
            .expect("active hold");
        assert_eq!(hold.reason, AccountHoldReason::VerificationRequired);
        assert_eq!(
            hold.action_url.as_deref(),
            Some("https://accounts.google.com/signin/continue?plt=1")
        );
        assert_eq!(hold.learn_more_url, None);

        // OAuth refresh increments status_version but keeps connection_id:
        // a newer failure during/after token refresh MUST still update the hold.
        let lease = gw
            .storage
            .oauth_credentials()
            .try_begin_refresh(&provider.id, oauth.status_version)
            .await?
            .expect("refresh lease");
        gw.storage
            .oauth_credentials()
            .complete_refresh(
                &provider.id,
                lease.status_version,
                UpsertOAuthCredential {
                    driver_key: "antigravity".into(),
                    scheme: "oauth".into(),
                    access_token: "tok-2".into(),
                    refresh_token: Some("rt-2".into()),
                    ..Default::default()
                },
            )
            .await?;
        assert!(
            gw.admin()
                .get_provider_account_hold(&provider.id)
                .await?
                .is_some(),
            "OAuth token refresh must NOT automatically clear account hold"
        );

        // Manual reset (force = true) clears hold immediately without probing upstream.
        let resumed = gw
            .admin()
            .resume_provider_account_hold(&provider.id, true)
            .await?
            .expect("provider exists");
        assert_eq!(resumed.status, ProviderAccountHoldResumeStatus::Resumed);
        assert!(resumed.forced);
        assert!(resumed.account_hold.is_none());
        assert!(
            !gw.storage
                .providers()
                .account_held_provider_ids()
                .await?
                .contains(&provider.id)
        );

        // Stale in-flight request that started BEFORE manual reset (t1) MUST be rejected.
        let stale = gw
            .record_provider_account_hold(
                &provider.id,
                ProviderAccountHoldEvidence {
                    provider_revision: provider.revision,
                    oauth_connection_id: Some(oauth.connection_id.clone()),
                    started_at_micros: t1,
                    reason: AccountHoldReason::VerificationRequired,
                    source_operation: "infer".into(),
                    account_label: None,
                    action_url: None,
                    learn_more_url: None,
                },
            )
            .await;
        assert!(!stale, "stale request before clear must not resurrect hold");
        assert!(
            gw.admin()
                .get_provider_account_hold(&provider.id)
                .await?
                .is_none()
        );

        // A brand-new request starting AFTER manual reset CAN re-hold the account.
        let t2 = chrono::Utc::now().timestamp_micros() + 10_000;
        let reheld = gw
            .record_provider_account_hold(
                &provider.id,
                ProviderAccountHoldEvidence {
                    provider_revision: provider.revision,
                    oauth_connection_id: Some(oauth.connection_id.clone()),
                    started_at_micros: t2,
                    reason: AccountHoldReason::AppealRequired,
                    source_operation: "allowance".into(),
                    account_label: None,
                    action_url: Some("https://accounts.google.com/appeal".into()),
                    learn_more_url: None,
                },
            )
            .await;
        assert!(reheld);

        // Stale OAuth connection_id is rejected after reconnect.
        let wrong_conn = gw
            .record_provider_account_hold(
                &provider.id,
                ProviderAccountHoldEvidence {
                    provider_revision: provider.revision,
                    oauth_connection_id: Some("other-connection".into()),
                    started_at_micros: t2 + 1000,
                    reason: AccountHoldReason::AccountSuspended,
                    source_operation: "infer".into(),
                    account_label: None,
                    action_url: None,
                    learn_more_url: None,
                },
            )
            .await;
        assert!(!wrong_conn);

        // Verified connection check clears hold atomically.
        let latest_oauth = gw
            .storage
            .oauth_credentials()
            .get(&provider.id)
            .await?
            .expect("oauth");
        let wrote = gw
            .storage
            .providers()
            .record_test_result(
                &provider.id,
                ProviderCredentialVersion {
                    provider_revision: provider.revision,
                    oauth_status_version: Some(latest_oauth.status_version),
                },
                ProviderConnectionCheckWrite {
                    success: true,
                    credentials_verified: true,
                },
            )
            .await?;
        assert!(wrote);
        assert!(
            gw.admin()
                .get_provider_account_hold(&provider.id)
                .await?
                .is_none()
        );

        // Credential update clears hold atomically on API-key provider.
        let api_provider = seed_provider(&gw, "openai-api", "apikey", Some("antigravity")).await?;
        let held_api = gw
            .record_provider_account_hold(
                &api_provider.id,
                ProviderAccountHoldEvidence {
                    provider_revision: api_provider.revision,
                    oauth_connection_id: None,
                    started_at_micros: chrono::Utc::now().timestamp_micros(),
                    reason: AccountHoldReason::AccountSuspended,
                    source_operation: "infer".into(),
                    account_label: None,
                    action_url: None,
                    learn_more_url: None,
                },
            )
            .await;
        assert!(held_api);
        gw.storage
            .providers()
            .update(
                &api_provider.id,
                UpdateProvider {
                    api_key: Some("sk-rotated".into()),
                    ..Default::default()
                },
            )
            .await?;
        assert!(
            gw.admin()
                .get_provider_account_hold(&api_provider.id)
                .await?
                .is_none()
        );

        // Resume on unknown provider returns None (HTTP 404).
        assert!(
            gw.admin()
                .resume_provider_account_hold("missing-id", true)
                .await?
                .is_none()
        );
        Ok(())
    }
}
