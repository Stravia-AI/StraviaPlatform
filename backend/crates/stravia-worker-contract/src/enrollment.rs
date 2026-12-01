//! Remote worker enrollment exchange DTOs (`POST /worker/v1/enroll`).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::{InstanceId, WorkerId};
use crate::secret::RedactedSecret;
use crate::version::ProtocolVersion;

/// Request payload sent by a remote worker to `POST /worker/v1/enroll`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollRequest {
    pub protocol_version: ProtocolVersion,
    pub worker_software_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
}

/// Response payload returned by Platform for `POST /worker/v1/enroll`.
///
/// `worker_credential` is wrapped in [`RedactedSecret`] so neither `Debug` nor
/// `Display` ever exposes the plaintext credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollResponse {
    pub worker_id: WorkerId,
    pub instance_id: InstanceId,
    pub worker_credential: RedactedSecret,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_key_id: Option<String>,
}

impl fmt::Display for EnrollResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "EnrollResponse(worker_id={}, instance_id={}, worker_credential={}",
            self.worker_id, self.instance_id, self.worker_credential
        )?;
        if let Some(key_id) = &self.credential_key_id {
            write!(f, ", credential_key_id={key_id}")?;
        }
        f.write_str(")")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::WORKER_CREDENTIAL_PREFIX;
    use crate::ids::{InstanceId, WorkerId};
    use crate::secret::{REDACTED_PLACEHOLDER, RedactedSecret};
    use crate::version::ProtocolVersion;

    #[test]
    fn enroll_request_roundtrip_minimal_and_full_and_forward_compat() {
        let minimal = EnrollRequest {
            protocol_version: ProtocolVersion::CURRENT,
            worker_software_version: "0.1.0".to_owned(),
            hostname: None,
            os: None,
            arch: None,
        };
        let minimal_json = serde_json::to_value(&minimal).unwrap();
        assert_eq!(
            minimal_json,
            serde_json::json!({
                "protocol_version": { "major": 1, "minor": 0 },
                "worker_software_version": "0.1.0"
            })
        );
        assert_eq!(
            serde_json::from_value::<EnrollRequest>(minimal_json).unwrap(),
            minimal
        );

        let full = EnrollRequest {
            protocol_version: ProtocolVersion::new(1, 2),
            worker_software_version: "0.2.0-rc.1".to_owned(),
            hostname: Some("gpu-node-01".to_owned()),
            os: Some("linux".to_owned()),
            arch: Some("x86_64".to_owned()),
        };
        let full_json = serde_json::to_string(&full).unwrap();
        assert_eq!(
            serde_json::from_str::<EnrollRequest>(&full_json).unwrap(),
            full
        );

        // Forward-compat: newer minor fields MUST be ignored rather than rejected.
        let future_json = r#"{
            "protocol_version": { "major": 1, "minor": 3 },
            "worker_software_version": "0.3.0",
            "hostname": "future-worker",
            "future_capability_hint": ["streaming_v2"]
        }"#;
        let parsed: EnrollRequest = serde_json::from_str(future_json).unwrap();
        assert_eq!(parsed.protocol_version, ProtocolVersion::new(1, 3));
        assert_eq!(parsed.hostname.as_deref(), Some("future-worker"));
        assert_eq!(parsed.os, None);
        assert_eq!(parsed.arch, None);
    }

    #[test]
    fn enroll_response_roundtrip_and_redacts_credential_in_debug_and_display() {
        let raw_secret = format!("{WORKER_CREDENTIAL_PREFIX}live_secret_token_9911");
        let response = EnrollResponse {
            worker_id: WorkerId::new("0194f0a0-0000-7000-8000-000000000001"),
            instance_id: InstanceId::new("inst-prod-01"),
            worker_credential: RedactedSecret::new(raw_secret.clone()),
            credential_key_id: Some("key-2026-01".to_owned()),
        };

        let debug_out = format!("{response:?}");
        assert!(
            !debug_out.contains(&raw_secret),
            "EnrollResponse Debug leaked credential: {debug_out}"
        );
        assert!(debug_out.contains(REDACTED_PLACEHOLDER));

        let display_out = format!("{response}");
        assert!(
            !display_out.contains(&raw_secret),
            "EnrollResponse Display leaked credential: {display_out}"
        );
        assert!(display_out.contains(REDACTED_PLACEHOLDER));
        assert!(display_out.contains("0194f0a0-0000-7000-8000-000000000001"));
        assert!(display_out.contains("inst-prod-01"));

        let wire = serde_json::to_value(&response).unwrap();
        assert_eq!(wire["worker_credential"], raw_secret);
        assert_eq!(wire["credential_key_id"], "key-2026-01");
        assert_eq!(
            serde_json::from_value::<EnrollResponse>(wire).unwrap(),
            response
        );

        // Optional credential_key_id omitted when None + forward-compat unknown fields.
        let minimal_wire = serde_json::json!({
            "worker_id": "0194f0a0-0000-7000-8000-000000000002",
            "instance_id": "inst-prod-02",
            "worker_credential": "swk_minimal_cred_42",
            "future_notice": true
        });
        let minimal: EnrollResponse = serde_json::from_value(minimal_wire).unwrap();
        assert_eq!(minimal.credential_key_id, None);
        assert_eq!(
            minimal.worker_credential.expose_secret(),
            "swk_minimal_cred_42"
        );
        let serialized = serde_json::to_value(&minimal).unwrap();
        assert!(serialized.get("credential_key_id").is_none());
    }
}
