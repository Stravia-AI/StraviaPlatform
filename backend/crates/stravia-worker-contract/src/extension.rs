//! Namespace-scoped generic extension RPC channel messages
//! (`ExtRequest`, `ExtResponse`, `ExtEvent`, `ExtCancel`) and explicit
//! [`PayloadEncoding`] metadata.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{TaskCancelReason, TaskError};
use crate::ids::{ExtSessionId, RequestId};
use crate::transfer::TransferGrant;

/// Explicit wire encoding applied to an inline extension response payload.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PayloadEncoding {
    #[default]
    Identity,
    Zstd,
    Gzip,
}

impl PayloadEncoding {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
        }
    }
}

impl fmt::Display for PayloadEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Platform-to-Worker namespaced extension RPC request.
///
/// Always carries a relative `timeout_ms` budget (never an absolute deadline)
/// and opaque JSON `payload` so core protocol crates remain extension-agnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtRequest {
    pub request_id: RequestId,
    pub namespace: String,
    pub op: String,
    pub timeout_ms: u64,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub transfer_grants: BTreeMap<String, TransferGrant>,
}

/// Terminal outcome carried inside [`ExtResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExtOutcome {
    Ok {
        #[serde(default)]
        payload: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encoding: Option<PayloadEncoding>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compressed_bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decompressed_bytes: Option<usize>,
    },
    Err {
        error: TaskError,
    },
}

/// Worker-to-Platform namespaced extension RPC response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtResponse {
    pub request_id: RequestId,
    pub namespace: String,
    pub outcome: ExtOutcome,
}

/// Worker-to-Platform unsolicited namespaced extension event notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtEvent {
    pub namespace: String,
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<ExtSessionId>,
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// Platform-to-Worker cancellation signal for an in-flight extension RPC request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtCancel {
    pub request_id: RequestId,
    pub namespace: String,
    pub reason: TaskCancelReason,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::error::TaskErrorCode;
    use crate::secret::REDACTED_PLACEHOLDER;
    use crate::task::validate_compressed_text_payload_bytes;
    use crate::transfer::{TransferAuthMode, TransferMethod};

    #[test]
    fn payload_encoding_roundtrip_and_display() {
        assert_eq!(PayloadEncoding::default(), PayloadEncoding::Identity);
        for (variant, expected) in [
            (PayloadEncoding::Identity, "identity"),
            (PayloadEncoding::Zstd, "zstd"),
            (PayloadEncoding::Gzip, "gzip"),
        ] {
            let val = serde_json::to_value(variant).unwrap();
            assert_eq!(val, json!(expected));
            assert_eq!(variant.as_str(), expected);
            assert_eq!(variant.to_string(), expected);
            assert_eq!(
                serde_json::from_value::<PayloadEncoding>(val).unwrap(),
                variant
            );
        }
    }

    #[test]
    fn ext_request_response_event_and_cancel_roundtrip() {
        let mut grants = BTreeMap::new();
        grants.insert(
            "upload".to_owned(),
            TransferGrant {
                url: "/worker/v1/transfers/ext_secret_tok_123".to_owned(),
                method: TransferMethod::Put,
                auth_mode: TransferAuthMode::WorkerBearer,
                expires_in_ms: 900_000,
                expires_at_unix_ms: None,
                expected_sha256: None,
                max_bytes: Some(10_485_760),
                allowed_mime_prefixes: vec!["text/".to_owned()],
            },
        );

        let req = ExtRequest {
            request_id: RequestId::new("req_ext_1"),
            namespace: "example.ext.v1".to_owned(),
            op: "render_document".to_owned(),
            timeout_ms: 30_000,
            payload: json!({ "url": "https://docs.example.com", "format": "html" }),
            transfer_grants: grants,
        };
        let req_val = serde_json::to_value(&req).unwrap();
        assert_eq!(req_val["timeout_ms"], json!(30_000));
        assert!(req_val.get("deadline_at").is_none());
        assert_eq!(req_val["namespace"], json!("example.ext.v1"));
        assert_eq!(serde_json::from_value::<ExtRequest>(req_val).unwrap(), req);

        let ok_zstd = ExtResponse {
            request_id: RequestId::new("req_ext_1"),
            namespace: "example.ext.v1".to_owned(),
            outcome: ExtOutcome::Ok {
                payload: json!({ "content_b64": "KLUv/Q==" }),
                encoding: Some(PayloadEncoding::Zstd),
                compressed_bytes: Some(4 * 1024 * 1024),
                decompressed_bytes: Some(10 * 1024 * 1024),
            },
        };
        let ok_zstd_val = serde_json::to_value(&ok_zstd).unwrap();
        assert_eq!(ok_zstd_val["outcome"]["status"], json!("ok"));
        assert_eq!(ok_zstd_val["outcome"]["encoding"], json!("zstd"));
        assert_eq!(
            serde_json::from_value::<ExtResponse>(ok_zstd_val).unwrap(),
            ok_zstd
        );
        if let ExtOutcome::Ok {
            compressed_bytes: Some(c),
            decompressed_bytes,
            ..
        } = ok_zstd.outcome
        {
            assert_eq!(
                validate_compressed_text_payload_bytes(c, decompressed_bytes),
                Ok(())
            );
        }

        let ok_gzip = ExtResponse {
            request_id: RequestId::new("req_ext_2"),
            namespace: "example.ext.v1".to_owned(),
            outcome: ExtOutcome::Ok {
                payload: json!({ "content_b64": "H4sI" }),
                encoding: Some(PayloadEncoding::Gzip),
                compressed_bytes: Some(1024),
                decompressed_bytes: Some(4096),
            },
        };
        let ok_gzip_val = serde_json::to_value(&ok_gzip).unwrap();
        assert_eq!(ok_gzip_val["outcome"]["encoding"], json!("gzip"));
        assert_eq!(
            serde_json::from_value::<ExtResponse>(ok_gzip_val).unwrap(),
            ok_gzip
        );

        let err_res = ExtResponse {
            request_id: RequestId::new("req_ext_3"),
            namespace: "vendor.custom.v1".to_owned(),
            outcome: ExtOutcome::Err {
                error: TaskError::new(
                    TaskErrorCode::CapabilityDisabled,
                    "extension capability disabled by policy",
                ),
            },
        };
        let err_val = serde_json::to_value(&err_res).unwrap();
        assert_eq!(err_val["outcome"]["status"], json!("err"));
        assert_eq!(
            err_val["outcome"]["error"]["code"],
            json!("capability_disabled")
        );
        assert_eq!(
            serde_json::from_value::<ExtResponse>(err_val).unwrap(),
            err_res
        );

        let event_with_session = ExtEvent {
            namespace: "example.ext.v1".to_owned(),
            event: "session.state_changed".to_owned(),
            session_id: Some(ExtSessionId::new("ext_sess_01")),
            payload: json!({ "state": "ready" }),
        };
        let event_val = serde_json::to_value(&event_with_session).unwrap();
        assert_eq!(event_val["session_id"], json!("ext_sess_01"));
        assert_eq!(
            serde_json::from_value::<ExtEvent>(event_val).unwrap(),
            event_with_session
        );

        let event_without_session = ExtEvent {
            namespace: "example.ext.v1".to_owned(),
            event: "heartbeat.ping".to_owned(),
            session_id: None,
            payload: json!(null),
        };
        let event_no_sess_val = serde_json::to_value(&event_without_session).unwrap();
        assert!(event_no_sess_val.get("session_id").is_none());
        assert_eq!(
            serde_json::from_value::<ExtEvent>(event_no_sess_val).unwrap(),
            event_without_session
        );

        let cancel = ExtCancel {
            request_id: RequestId::new("req_ext_1"),
            namespace: "example.ext.v1".to_owned(),
            reason: TaskCancelReason::ExecutionTimeout,
        };
        let cancel_val = serde_json::to_value(&cancel).unwrap();
        assert_eq!(cancel_val["reason"], json!("execution_timeout"));
        assert_eq!(
            serde_json::from_value::<ExtCancel>(cancel_val).unwrap(),
            cancel
        );
    }

    #[test]
    fn ext_messages_ignore_unknown_fields_and_handle_unknown_cancel_reason() {
        let req: ExtRequest = serde_json::from_value(json!({
            "request_id": "req_future",
            "namespace": "vendor.custom.v1",
            "op": "ping",
            "timeout_ms": 5000,
            "future_trace": "abc"
        }))
        .unwrap();
        assert_eq!(req.payload, serde_json::Value::Null);
        assert!(req.transfer_grants.is_empty());

        let resp: ExtResponse = serde_json::from_value(json!({
            "request_id": "req_future",
            "namespace": "vendor.custom.v1",
            "future_latency_ms": 12,
            "outcome": {
                "status": "ok",
                "future_compression_level": 3
            }
        }))
        .unwrap();
        assert_eq!(
            resp.outcome,
            ExtOutcome::Ok {
                payload: serde_json::Value::Null,
                encoding: None,
                compressed_bytes: None,
                decompressed_bytes: None,
            }
        );

        let event: ExtEvent = serde_json::from_value(json!({
            "namespace": "vendor.custom.v1",
            "event": "notice",
            "future_seq": 7
        }))
        .unwrap();
        assert!(event.session_id.is_none());
        assert_eq!(event.payload, serde_json::Value::Null);

        let cancel: ExtCancel = serde_json::from_value(json!({
            "request_id": "req_future",
            "namespace": "vendor.custom.v1",
            "reason": "future_cancel_cause",
            "future_actor": "system"
        }))
        .unwrap();
        assert_eq!(cancel.reason, TaskCancelReason::Unknown);
    }

    #[test]
    fn ext_request_debug_redacts_embedded_transfer_grants() {
        let mut grants = BTreeMap::new();
        grants.insert(
            "bearer".to_owned(),
            TransferGrant {
                url: "/worker/v1/transfers/ext_bearer_secret_xyz".to_owned(),
                method: TransferMethod::Put,
                auth_mode: TransferAuthMode::WorkerBearer,
                expires_in_ms: 900_000,
                expires_at_unix_ms: None,
                expected_sha256: None,
                max_bytes: None,
                allowed_mime_prefixes: Vec::new(),
            },
        );
        grants.insert(
            "presigned".to_owned(),
            TransferGrant {
                url: "https://storage.example.com/obj?X-Amz-Signature=ext_sig_secret_777"
                    .to_owned(),
                method: TransferMethod::Get,
                auth_mode: TransferAuthMode::PresignedUrl,
                expires_in_ms: 900_000,
                expires_at_unix_ms: None,
                expected_sha256: None,
                max_bytes: None,
                allowed_mime_prefixes: Vec::new(),
            },
        );

        let req = ExtRequest {
            request_id: RequestId::new("req_ext_secret"),
            namespace: "example.ext.v1".to_owned(),
            op: "process".to_owned(),
            timeout_ms: 10_000,
            payload: json!({ "mode": "safe" }),
            transfer_grants: grants,
        };

        let debug_str = format!("{req:?}");
        assert!(
            !debug_str.contains("ext_bearer_secret_xyz"),
            "bearer transfer token leaked in ExtRequest Debug: {debug_str}"
        );
        assert!(
            !debug_str.contains("ext_sig_secret_777"),
            "presigned query signature leaked in ExtRequest Debug: {debug_str}"
        );
        assert!(
            debug_str.contains(REDACTED_PLACEHOLDER),
            "expected redacted placeholder in ExtRequest Debug: {debug_str}"
        );
    }
}
