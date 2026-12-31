use serde::{Deserialize, Serialize};

use stravia_vendor_sdk::{AccountHoldReason, AccountHoldSignal, ConnectionCheckVerification};

use super::AdminService;
use super::provider_allowance::ProviderAllowanceErrorCategory;
use super::provider_connection::probe_saved_connection;
use stravia_core::db::models::{ProviderAccountHold, ProviderConnectionCheckResult};

pub use stravia_core::admin_seam::validate_account_hold_url;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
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

/// Safe links for the current restriction. Only active appeals may reuse stored URLs.
#[derive(Debug, Default, Serialize)]
pub struct ProviderAccountHoldLinks {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub learn_more_url: Option<String>,
}

impl ProviderAccountHoldLinks {
    fn from_signal(reason: AccountHoldReason, signal: Option<AccountHoldSignal>) -> Self {
        let Some(signal) = signal.filter(|signal| signal.reason == reason) else {
            return Self::default();
        };
        Self {
            action_url: signal
                .action_url
                .as_deref()
                .and_then(validate_account_hold_url),
            learn_more_url: signal
                .learn_more_url
                .as_deref()
                .and_then(validate_account_hold_url),
        }
    }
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

    /// Fetch safe links for an active hold or a legacy verification snapshot.
    /// Matching probe URLs take precedence; only an unchanged, active appeal
    /// supplies missing fields from storage. Never resolves a hold, writes a
    /// connection check or publishes an allowance. Missing providers return `None`;
    /// storage and probe execution errors propagate to the caller.
    pub async fn provider_account_hold_links(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Option<ProviderAccountHoldLinks>> {
        let Some(provider) = self.gw.storage.providers().get(provider_id).await? else {
            return Ok(None);
        };
        if !provider.is_enabled || provider.credential_invalid() {
            return Ok(Some(ProviderAccountHoldLinks::default()));
        }
        let providers = self.gw.storage.providers();
        let initial = providers.account_hold(provider_id).await?;
        let allowance = self.supports_provider_allowance(&provider);
        let reason = match initial
            .as_ref()
            .filter(|state| state.held)
            .and_then(|state| state.reason)
        {
            Some(reason) => reason,
            None if allowance => {
                let Some(verification) = self
                    .get_provider_allowance(provider_id)
                    .await?
                    .and_then(|snapshot| snapshot.error?.verification)
                else {
                    return Ok(Some(ProviderAccountHoldLinks::default()));
                };
                verification.hold_reason()
            }
            None => return Ok(Some(ProviderAccountHoldLinks::default())),
        };
        let signal = if allowance {
            self.probe_provider_allowance(provider_id, true)
                .await?
                .and_then(|probe| probe.fresh_links)
        } else {
            probe_saved_connection(self, provider_id, true).await?.1
        };
        // A reset, reconnect or newer challenge during the probe invalidates this link.
        if providers.account_hold(provider_id).await? != initial {
            return Ok(Some(ProviderAccountHoldLinks::default()));
        }
        let mut links = ProviderAccountHoldLinks::from_signal(reason, signal);
        // 申诉地址可能只出现在数据面的拒绝响应中；一次性验证链接不能复用。
        if let Some(hold) = initial
            .filter(|state| state.held && state.reason == Some(AccountHoldReason::AppealRequired))
        {
            links.action_url = links.action_url.or_else(|| {
                hold.action_url
                    .as_deref()
                    .and_then(validate_account_hold_url)
            });
            links.learn_more_url = links.learn_more_url.or_else(|| {
                hold.learn_more_url
                    .as_deref()
                    .and_then(validate_account_hold_url)
            });
        }
        Ok(Some(links))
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
            let probe = self.probe_provider_allowance(provider_id, false).await?;
            let remaining_hold =
                self.get_provider_account_hold(provider_id)
                    .await
                    .map_err(|error| {
                        if probe.is_some() {
                            error.context(crate::OperationCommitted)
                        } else {
                            error
                        }
                    })?;
            return Ok(Some(if let Some(mut hold) = remaining_hold {
                let (fresh_links, error) = probe
                    .map(|probe| (probe.fresh_links, probe.snapshot.error))
                    .unwrap_or_default();
                // The stored hold supplies status and metadata, not this probe's links.
                let links = ProviderAccountHoldLinks::from_signal(hold.reason, fresh_links);
                hold.action_url = links.action_url;
                hold.learn_more_url = links.learn_more_url;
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

        let (check, signal) = probe_saved_connection(self, provider_id, false).await?;
        let Some(mut hold) = self
            .get_provider_account_hold(provider_id)
            .await
            .map_err(|error| error.context(crate::OperationCommitted))?
        else {
            return Ok(Some(ProviderAccountHoldResumeResult {
                provider_id: provider.id,
                status: ProviderAccountHoldResumeStatus::Resumed,
                forced: false,
                probe: Some("connection_check".into()),
                account_hold: None,
                message: None,
            }));
        };
        let links = ProviderAccountHoldLinks::from_signal(hold.reason, signal);
        hold.action_url = links.action_url;
        hold.learn_more_url = links.learn_more_url;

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
    use crate::GatewayAdminExt;
    use stravia_core::db::models::{
        CreateProviderRecord, ProviderAccountHoldEvidence, ProviderCredentialVersion,
        UpdateProvider, UpsertOAuthCredential,
    };
    use stravia_core::storage::traits::ProviderConnectionCheckWrite;
    use stravia_vendor_sdk::AccountHoldReason;

    async fn sqlite_gateway() -> anyhow::Result<(tempfile::TempDir, stravia_core::Gateway)> {
        let dir = tempfile::tempdir()?;
        let config = stravia_core::config::GatewayConfig {
            data_dir: dir.path().to_path_buf(),
            allowance_background_refresh: false,
            ..Default::default()
        };
        let gw = stravia_core::Gateway::new(config).await?;
        Ok((dir, gw))
    }

    async fn seed_provider(
        gw: &stravia_core::Gateway,
        name: &str,
        auth_mode: &str,
        vendor: Option<&str>,
    ) -> anyhow::Result<stravia_core::db::models::Provider> {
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
                rpm_limit: None,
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
    async fn account_hold_links_revalidate_stored_appeal_fields_independently() -> anyhow::Result<()>
    {
        let (_dir, gw) = sqlite_gateway().await?;
        let provider = seed_provider(&gw, "missing-vendor", "apikey", None).await?;
        // 绕过 Gateway 的写入校验，模拟存储中已有不安全的地址。
        let providers = gw.storage.providers();
        let evidence = ProviderAccountHoldEvidence {
            provider_revision: provider.revision,
            oauth_connection_id: None,
            started_at_micros: chrono::Utc::now().timestamp_micros(),
            reason: AccountHoldReason::AppealRequired,
            source_operation: "infer".into(),
            account_label: None,
            action_url: Some("javascript:alert(1)".into()),
            learn_more_url: Some("https://support.example.test/appeal".into()),
        };
        assert!(
            providers
                .record_account_hold(&provider.id, &evidence)
                .await?
        );
        let admin = gw.admin();
        let links = admin
            .provider_account_hold_links(&provider.id)
            .await?
            .expect("provider exists");
        assert_eq!(links.action_url, None);
        assert_eq!(links.learn_more_url, evidence.learn_more_url);
        assert!(
            admin
                .get_provider_account_hold(&provider.id)
                .await?
                .is_some()
        );
        Ok(())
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

        // The Gateway pool requires a SQLite write lease even for a conditional no-op.
        assert!(
            !gw.storage
                .providers()
                .resolve_verified_account_hold(&provider.id, t1)
                .await?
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

        // A credential check does not establish the outcome of an appeal.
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
            gw.storage
                .providers()
                .account_held_provider_ids()
                .await?
                .contains(&provider.id)
        );
        gw.storage
            .providers()
            .update(
                &provider.id,
                UpdateProvider {
                    vendor_options: Some(Default::default()),
                    ..Default::default()
                },
            )
            .await?;
        assert!(
            gw.admin()
                .get_provider_account_hold(&provider.id)
                .await?
                .is_some()
        );
        // Reauthorization rotates connection_id; a plain token refresh does not.
        gw.storage
            .oauth_credentials()
            .upsert(
                &provider.id,
                UpsertOAuthCredential {
                    driver_key: "antigravity".into(),
                    scheme: "oauth".into(),
                    access_token: "reauthorized".into(),
                    ..Default::default()
                },
            )
            .await?;
        gw.storage
            .providers()
            .update(
                &provider.id,
                UpdateProvider {
                    auth_mode: Some("oauth".into()),
                    ..Default::default()
                },
            )
            .await?;
        assert!(
            gw.admin()
                .get_provider_account_hold(&provider.id)
                .await?
                .is_none()
        );
        assert!(
            !gw.storage
                .providers()
                .account_held_provider_ids()
                .await?
                .contains(&provider.id)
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
