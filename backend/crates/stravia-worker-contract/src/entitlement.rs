//! CE/EE-neutral effective capability entitlement bundle, node policy, proxy
//! policy, and opaque official grant envelope DTOs.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::WorkerModelId;
use crate::secret::RedactedSecret;
use crate::state::WorkerCapability;

/// Outbound HTTP/SOCKS proxy override pushed from Platform to a Worker node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum OutboundProxyPolicy {
    None,
    System,
    Explicit {
        /// Proxy URL wrapped in [`RedactedSecret`] so embedded `user:pass@` never leaks.
        url: RedactedSecret,
        #[serde(default)]
        no_proxy: Vec<String>,
    },
}

impl fmt::Display for OutboundProxyPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("none"),
            Self::System => f.write_str("system"),
            Self::Explicit { url, no_proxy } => {
                write!(f, "explicit(url={url}, no_proxy={no_proxy:?})")
            }
        }
    }
}

/// Platform-side node capability tightening, hard resource caps, and operational tuning.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodePolicy {
    /// Explicit capability denylist (tightens effective capabilities).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_capabilities: Vec<WorkerCapability>,
    /// Optional capability allowlist (`None` means no allowlist narrowing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_capabilities: Option<Vec<WorkerCapability>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vram_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_sessions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_tasks: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_download_bytes_per_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_unload_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_warm: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep_warm_models: Vec<WorkerModelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_override: Option<OutboundProxyPolicy>,
    /// Namespace-keyed opaque policy extensions (keeps CE neutral).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extension_policies: BTreeMap<String, serde_json::Value>,
}

/// Opaque signed official credential carrier; CE never embeds verification logic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficialGrantEnvelope {
    /// Wire credential format identifier (e.g. `"stravia2"`).
    pub format: String,
    pub token: RedactedSecret,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_at_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix: Option<i64>,
}

impl fmt::Display for OfficialGrantEnvelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "OfficialGrantEnvelope(format={}, token={}",
            self.format, self.token
        )?;
        if let Some(issued_at) = self.issued_at_unix {
            write!(f, ", issued_at_unix={issued_at}")?;
        }
        if let Some(expires_at) = self.expires_at_unix {
            write!(f, ", expires_at_unix={expires_at}")?;
        }
        f.write_str(")")
    }
}

/// Monotonically versioned entitlement bundle pushed during `HelloAck` and `EntitlementUpdate`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveEntitlementBundle {
    pub generation: u64,
    #[serde(default)]
    pub node_policy: NodePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_grant: Option<OfficialGrantEnvelope>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::ids::WorkerModelId;
    use crate::secret::{REDACTED_PLACEHOLDER, RedactedSecret};
    use crate::state::WorkerCapability;

    #[test]
    fn outbound_proxy_policy_roundtrip_and_redaction() {
        let none_json = serde_json::to_value(&OutboundProxyPolicy::None).unwrap();
        assert_eq!(none_json, serde_json::json!({ "mode": "none" }));
        assert_eq!(
            serde_json::from_value::<OutboundProxyPolicy>(none_json).unwrap(),
            OutboundProxyPolicy::None
        );
        assert_eq!(OutboundProxyPolicy::None.to_string(), "none");

        let system_json = serde_json::to_value(&OutboundProxyPolicy::System).unwrap();
        assert_eq!(system_json, serde_json::json!({ "mode": "system" }));
        assert_eq!(
            serde_json::from_value::<OutboundProxyPolicy>(system_json).unwrap(),
            OutboundProxyPolicy::System
        );
        assert_eq!(OutboundProxyPolicy::System.to_string(), "system");

        let raw_proxy_url = "http://proxy_user:super_secret_pw@proxy.internal:8080";
        let explicit = OutboundProxyPolicy::Explicit {
            url: RedactedSecret::new(raw_proxy_url),
            no_proxy: vec!["localhost".to_owned(), "127.0.0.1".to_owned()],
        };

        let debug_out = format!("{explicit:?}");
        assert!(
            !debug_out.contains("proxy_user") && !debug_out.contains("super_secret_pw"),
            "OutboundProxyPolicy::Explicit Debug leaked credentials: {debug_out}"
        );
        assert!(debug_out.contains(REDACTED_PLACEHOLDER));

        let display_out = format!("{explicit}");
        assert!(
            !display_out.contains("proxy_user") && !display_out.contains("super_secret_pw"),
            "OutboundProxyPolicy::Explicit Display leaked credentials: {display_out}"
        );
        assert!(display_out.contains(REDACTED_PLACEHOLDER));

        let wire = serde_json::to_value(&explicit).unwrap();
        assert_eq!(wire["mode"], "explicit");
        assert_eq!(wire["url"], raw_proxy_url);
        assert_eq!(
            serde_json::from_value::<OutboundProxyPolicy>(wire).unwrap(),
            explicit
        );

        // Omitted no_proxy defaults to empty Vec; unknown fields ignored.
        let minimal_explicit: OutboundProxyPolicy = serde_json::from_value(serde_json::json!({
            "mode": "explicit",
            "url": "socks5://127.0.0.1:1080",
            "future_proxy_opt": 42
        }))
        .unwrap();
        assert_eq!(
            minimal_explicit,
            OutboundProxyPolicy::Explicit {
                url: RedactedSecret::new("socks5://127.0.0.1:1080"),
                no_proxy: Vec::new(),
            }
        );
    }

    #[test]
    fn node_policy_empty_and_full_roundtrip_and_forward_compat() {
        let empty = NodePolicy::default();
        let empty_json = serde_json::to_value(&empty).unwrap();
        assert_eq!(empty_json, serde_json::json!({}));
        assert_eq!(
            serde_json::from_value::<NodePolicy>(empty_json).unwrap(),
            empty
        );

        let mut extension_policies = BTreeMap::new();
        extension_policies.insert(
            "example.ext.v1".to_owned(),
            serde_json::json!({ "max_workers": 2, "mode": "strict" }),
        );

        let full = NodePolicy {
            disabled_capabilities: vec![WorkerCapability::ImageGeneration],
            allowed_capabilities: Some(vec![
                WorkerCapability::Tts,
                WorkerCapability::Stt,
                WorkerCapability::Custom("vendor.custom.v1".to_owned()),
            ]),
            max_vram_mb: Some(16_384),
            max_concurrent_sessions: Some(4),
            max_concurrent_tasks: Some(8),
            max_download_bytes_per_sec: Some(50 * 1024 * 1024),
            idle_unload_secs: Some(300),
            keep_warm: Some(true),
            keep_warm_models: vec![WorkerModelId::new("audiocpp/kokoro_82m_q8_0")],
            proxy_override: Some(OutboundProxyPolicy::Explicit {
                url: RedactedSecret::new("http://alice:secret_pass@corp-proxy.local:3128"),
                no_proxy: vec![".internal".to_owned()],
            }),
            extension_policies,
        };

        let wire = serde_json::to_string(&full).unwrap();
        assert_eq!(serde_json::from_str::<NodePolicy>(&wire).unwrap(), full);

        let future_policy: NodePolicy = serde_json::from_value(serde_json::json!({
            "max_vram_mb": 8192,
            "future_policy_knob": "enabled"
        }))
        .unwrap();
        assert_eq!(future_policy.max_vram_mb, Some(8192));
        assert!(future_policy.disabled_capabilities.is_empty());
        assert_eq!(future_policy.allowed_capabilities, None);
    }

    #[test]
    fn official_grant_envelope_roundtrip_and_redaction() {
        let raw_token = "stravia2.eyJzdWIiOiJ3b3JrZXItMSJ9.signed_secret_payload_xyz";
        let grant = OfficialGrantEnvelope {
            format: "stravia2".to_owned(),
            token: RedactedSecret::new(raw_token),
            issued_at_unix: Some(1_760_000_000),
            expires_at_unix: Some(1_760_086_400),
        };

        let debug_out = format!("{grant:?}");
        assert!(
            !debug_out.contains(raw_token) && !debug_out.contains("signed_secret_payload_xyz"),
            "OfficialGrantEnvelope Debug leaked token: {debug_out}"
        );
        assert!(debug_out.contains(REDACTED_PLACEHOLDER));

        let display_out = format!("{grant}");
        assert!(
            !display_out.contains(raw_token) && !display_out.contains("signed_secret_payload_xyz"),
            "OfficialGrantEnvelope Display leaked token: {display_out}"
        );
        assert!(display_out.contains(REDACTED_PLACEHOLDER));
        assert!(display_out.contains("stravia2"));

        let wire = serde_json::to_value(&grant).unwrap();
        assert_eq!(wire["format"], "stravia2");
        assert_eq!(wire["token"], raw_token);
        assert_eq!(
            serde_json::from_value::<OfficialGrantEnvelope>(wire).unwrap(),
            grant
        );

        let minimal: OfficialGrantEnvelope = serde_json::from_value(serde_json::json!({
            "format": "stravia2",
            "token": "opaque_signed_blob",
            "future_key_version": 2
        }))
        .unwrap();
        assert_eq!(minimal.issued_at_unix, None);
        assert_eq!(minimal.expires_at_unix, None);
        let serialized = serde_json::to_value(&minimal).unwrap();
        assert!(serialized.get("issued_at_unix").is_none());
        assert!(serialized.get("expires_at_unix").is_none());
    }

    #[test]
    fn effective_entitlement_bundle_ce_vs_ee_passthrough_and_redaction() {
        // CE shape: no official_grant; field omitted from JSON.
        let ce_bundle = EffectiveEntitlementBundle {
            generation: 1,
            node_policy: NodePolicy {
                max_vram_mb: Some(12_288),
                max_concurrent_sessions: Some(2),
                ..NodePolicy::default()
            },
            official_grant: None,
        };
        let ce_wire = serde_json::to_value(&ce_bundle).unwrap();
        assert!(ce_wire.get("official_grant").is_none());
        assert_eq!(ce_wire["generation"], 1);
        assert_eq!(
            serde_json::from_value::<EffectiveEntitlementBundle>(ce_wire).unwrap(),
            ce_bundle
        );

        // Minimal wire JSON defaults node_policy and official_grant.
        let minimal: EffectiveEntitlementBundle = serde_json::from_value(serde_json::json!({
            "generation": 0,
            "future_bundle_flag": true
        }))
        .unwrap();
        assert_eq!(minimal, EffectiveEntitlementBundle::default());

        // EE passthrough shape: opaque official_grant + explicit proxy secret.
        let raw_grant = "stravia2.payload.signature_secret_9876";
        let raw_proxy = "http://ops:top_secret_proxy@proxy.corp:8443";
        let ee_bundle = EffectiveEntitlementBundle {
            generation: 7,
            node_policy: NodePolicy {
                disabled_capabilities: vec![WorkerCapability::MediaPreprocess],
                max_download_bytes_per_sec: Some(20_000_000),
                idle_unload_secs: Some(600),
                keep_warm: Some(false),
                proxy_override: Some(OutboundProxyPolicy::Explicit {
                    url: RedactedSecret::new(raw_proxy),
                    no_proxy: vec!["10.0.0.0/8".to_owned()],
                }),
                ..NodePolicy::default()
            },
            official_grant: Some(OfficialGrantEnvelope {
                format: "stravia2".to_owned(),
                token: RedactedSecret::new(raw_grant),
                issued_at_unix: Some(1_760_100_000),
                expires_at_unix: Some(1_760_186_400),
            }),
        };

        let bundle_debug = format!("{ee_bundle:?}");
        assert!(!bundle_debug.contains(raw_grant));
        assert!(!bundle_debug.contains("top_secret_proxy"));
        assert!(bundle_debug.contains(REDACTED_PLACEHOLDER));

        let ee_wire = serde_json::to_string(&ee_bundle).unwrap();
        assert_eq!(
            serde_json::from_str::<EffectiveEntitlementBundle>(&ee_wire).unwrap(),
            ee_bundle
        );
    }
}
