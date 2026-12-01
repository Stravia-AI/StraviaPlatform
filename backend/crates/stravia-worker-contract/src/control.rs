//! Control-plane connection handshake, reconnect reconciliation, periodic telemetry,
//! incremental capacity/inventory updates, entitlement push, dual-key credential
//! rotation, draining, and graceful shutdown DTOs.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::entitlement::EffectiveEntitlementBundle;
use crate::error::HelloRejectCode;
use crate::ids::{ExtSessionId, InstanceId, JobId, PlatformProcessId, RuntimeId, TaskId};
use crate::model_download::ActiveDownloadJobSnapshot;
use crate::secret::RedactedSecret;
use crate::snapshot::{
    CapabilitySlot, InstalledComponentSnapshot, InstalledEngineRuntimeSnapshot, NodeSnapshot,
    TelemetrySnapshot, WorkerModelSnapshot,
};
use crate::state::WorkerCapability;
use crate::version::ProtocolVersion;

/// Namespace-neutral summary of an active extension session carried in
/// [`Hello::active_ext_sessions`] for reconnect reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveExtSessionSummary {
    pub namespace: String,
    pub session_id: ExtSessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

/// Initial Worker-to-Platform control-plane handshake message.
///
/// Carries the Worker's protocol version, supported feature flags, per-process
/// `runtime_id`, full [`NodeSnapshot`], and all four in-flight reconciliation
/// lists so Platform can reconcile brief disconnects versus full restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: ProtocolVersion,
    #[serde(default)]
    pub supported_features: Vec<String>,
    pub worker_software_version: String,
    pub runtime_id: RuntimeId,
    pub snapshot: NodeSnapshot,
    #[serde(default)]
    pub active_task_ids: Vec<TaskId>,
    #[serde(default)]
    pub completed_unacked_task_ids: Vec<TaskId>,
    #[serde(default)]
    pub active_ext_sessions: Vec<ActiveExtSessionSummary>,
    #[serde(default)]
    pub active_download_jobs: Vec<ActiveDownloadJobSnapshot>,
}

/// Exact reconciliation directives issued by Platform in [`HelloAck::Accepted`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileDirectives {
    #[serde(default)]
    pub retain_task_ids: Vec<TaskId>,
    #[serde(default)]
    pub resend_completed_task_ids: Vec<TaskId>,
    #[serde(default)]
    pub cancel_task_ids: Vec<TaskId>,
    #[serde(default)]
    pub retain_ext_sessions: Vec<ExtSessionId>,
    #[serde(default)]
    pub terminate_ext_sessions: Vec<ExtSessionId>,
    #[serde(default)]
    pub resume_download_job_ids: Vec<JobId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resend_completed_download_job_ids: Vec<JobId>,
    #[serde(default)]
    pub cancel_download_job_ids: Vec<JobId>,
}

/// Platform-to-Worker response to [`Hello`], tagged by `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HelloAck {
    Accepted {
        negotiated_minor: u16,
        #[serde(default)]
        enabled_features: Vec<String>,
        instance_id: InstanceId,
        platform_process_id: PlatformProcessId,
        entitlement: Box<EffectiveEntitlementBundle>,
        #[serde(default)]
        reconcile: Box<ReconcileDirectives>,
    },
    Rejected {
        code: HelloRejectCode,
        message: String,
        platform_protocol_version: ProtocolVersion,
        retryable: bool,
    },
}

/// Bidirectional periodic liveness heartbeat with optional Worker telemetry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetrySnapshot>,
}

/// Worker-to-Platform incremental concurrency slot update with monotonic `seq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityUpdate {
    pub seq: u64,
    #[serde(default)]
    pub capability_slots: Vec<CapabilitySlot>,
}

/// Worker-to-Platform incremental installed component, engine, model, and
/// capability inventory update with monotonic `seq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryUpdate {
    pub seq: u64,
    #[serde(default)]
    pub installed_components: Vec<InstalledComponentSnapshot>,
    #[serde(default)]
    pub installed_engines: Vec<InstalledEngineRuntimeSnapshot>,
    #[serde(default)]
    pub models: Vec<WorkerModelSnapshot>,
    #[serde(default)]
    pub available_capabilities: Vec<WorkerCapability>,
}

/// Platform-to-Worker hot-pushed effective entitlement and node policy update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntitlementUpdate {
    pub entitlement: EffectiveEntitlementBundle,
}

/// Platform-to-Worker dual-key online credential rotation command.
///
/// `new_credential` is wrapped in [`RedactedSecret`] so neither `Debug` nor
/// `Display` ever exposes the plaintext credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialRotate {
    pub new_key_id: String,
    pub new_credential: RedactedSecret,
    pub grace_period_secs: u64,
}

impl fmt::Display for CredentialRotate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CredentialRotate(new_key_id={}, new_credential={}, grace_period_secs={})",
            self.new_key_id, self.new_credential, self.grace_period_secs
        )
    }
}

/// Worker-to-Platform acknowledgment that a rotated credential has been persisted
/// and activated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialRotated {
    pub key_id: String,
}

/// Platform-to-Worker notification toggling administrative draining mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainNotice {
    pub draining: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Platform-to-Worker graceful shutdown notice advising reconnect backoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerGoingAway {
    pub reconnect_after_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::constants::CREDENTIAL_ROTATION_GRACE_SECS;
    use crate::secret::REDACTED_PLACEHOLDER;
    use crate::snapshot::{HardwareSnapshot, RuntimeSnapshot, StorageSnapshot};

    fn minimal_snapshot() -> NodeSnapshot {
        NodeSnapshot {
            hardware: HardwareSnapshot {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                hostname: None,
                cpu_model: "generic-x64".to_string(),
                cpu_cores: 8,
                total_memory_bytes: 16 * 1024 * 1024 * 1024,
                available_memory_bytes: 12 * 1024 * 1024 * 1024,
                gpu_devices: Vec::new(),
                storage: StorageSnapshot {
                    runtime_root_total_bytes: 100 * 1024 * 1024 * 1024,
                    runtime_root_available_bytes: 80 * 1024 * 1024 * 1024,
                    state_dir_available_bytes: None,
                },
            },
            runtime: RuntimeSnapshot {
                worker_software_version: "1.0.0".to_string(),
                protocol_version: ProtocolVersion::CURRENT,
                supported_features: Vec::new(),
                installed_components: Vec::new(),
                installed_engines: Vec::new(),
            },
            models: Vec::new(),
            capability_slots: Vec::new(),
            available_capabilities: Vec::new(),
        }
    }

    #[test]
    fn hello_defaults_missing_reconcile_lists_and_ignores_unknown_fields() {
        let snapshot_val = serde_json::to_value(minimal_snapshot()).unwrap();
        let decoded: Hello = serde_json::from_value(json!({
            "protocol_version": { "major": 1, "minor": 0 },
            "worker_software_version": "1.0.0",
            "runtime_id": "rt-01",
            "snapshot": snapshot_val,
            "future_handshake_hint": { "region": "ap-east" }
        }))
        .unwrap();

        assert!(decoded.supported_features.is_empty());
        assert!(decoded.active_task_ids.is_empty());
        assert!(decoded.completed_unacked_task_ids.is_empty());
        assert!(decoded.active_ext_sessions.is_empty());
        assert!(decoded.active_download_jobs.is_empty());
    }

    #[test]
    fn hello_ack_accepted_defaults_missing_reconcile_and_enabled_features() {
        let decoded: HelloAck = serde_json::from_value(json!({
            "status": "accepted",
            "negotiated_minor": 0,
            "instance_id": "inst-01",
            "platform_process_id": "proc-01",
            "entitlement": { "generation": 1 },
            "future_server_banner": "ok"
        }))
        .unwrap();

        match decoded {
            HelloAck::Accepted {
                negotiated_minor,
                enabled_features,
                instance_id,
                platform_process_id,
                entitlement,
                reconcile,
            } => {
                assert_eq!(negotiated_minor, 0);
                assert!(enabled_features.is_empty());
                assert_eq!(instance_id, "inst-01");
                assert_eq!(platform_process_id, "proc-01");
                assert_eq!(entitlement.generation, 1);
                assert_eq!(*reconcile, ReconcileDirectives::default());
            }
            HelloAck::Rejected { .. } => panic!("expected accepted variant"),
        }
    }

    #[test]
    fn heartbeat_drain_and_going_away_omit_none_optional_fields() {
        let hb_val = serde_json::to_value(Heartbeat {
            seq: 1,
            telemetry: None,
        })
        .unwrap();
        assert!(hb_val.get("telemetry").is_none());

        let drain_val = serde_json::to_value(DrainNotice {
            draining: false,
            reason: None,
        })
        .unwrap();
        assert!(drain_val.get("reason").is_none());

        let going_away_val = serde_json::to_value(ServerGoingAway {
            reconnect_after_ms: 1_000,
            reason: None,
        })
        .unwrap();
        assert!(going_away_val.get("reason").is_none());
    }

    #[test]
    fn credential_rotate_redacts_secret_in_debug_and_display_but_serializes_raw_wire_value() {
        let raw_secret = "swk_live_rotate_secret_abc123";
        let rotate = CredentialRotate {
            new_key_id: "key-v2".to_string(),
            new_credential: RedactedSecret::new(raw_secret),
            grace_period_secs: CREDENTIAL_ROTATION_GRACE_SECS,
        };

        let dbg = format!("{rotate:?}");
        let disp = format!("{rotate}");
        assert!(!dbg.contains(raw_secret));
        assert!(!disp.contains(raw_secret));
        assert!(dbg.contains(REDACTED_PLACEHOLDER));
        assert!(disp.contains(REDACTED_PLACEHOLDER));

        let wire = serde_json::to_value(&rotate).unwrap();
        assert_eq!(wire["new_credential"], raw_secret);
        let decoded: CredentialRotate = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded.new_credential.expose_secret(), raw_secret);
    }

    #[test]
    fn reconcile_directives_resend_completed_download_job_ids_defaults_skips_empty_and_roundtrips()
    {
        let empty = ReconcileDirectives::default();
        let empty_json = serde_json::to_value(&empty).unwrap();
        assert!(
            empty_json
                .get("resend_completed_download_job_ids")
                .is_none(),
            "empty resend_completed_download_job_ids should be omitted: {empty_json}"
        );
        let decoded_empty: ReconcileDirectives = serde_json::from_value(json!({})).unwrap();
        assert!(decoded_empty.resend_completed_download_job_ids.is_empty());

        let populated = ReconcileDirectives {
            resend_completed_download_job_ids: vec![JobId::new("dl-done-1")],
            ..ReconcileDirectives::default()
        };
        let pop_json = serde_json::to_value(&populated).unwrap();
        assert_eq!(
            pop_json["resend_completed_download_job_ids"],
            json!(["dl-done-1"])
        );
        assert_eq!(
            serde_json::from_value::<ReconcileDirectives>(pop_json).unwrap(),
            populated
        );
    }
}
