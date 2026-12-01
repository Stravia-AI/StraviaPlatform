//! Local model management, offline probing/importing, and content-addressed
//! storage garbage collection RPC DTOs.

use serde::{Deserialize, Serialize};

use crate::error::TaskError;
use crate::ids::{RequestId, WorkerEngineId, WorkerModelId};
use crate::snapshot::{ModelCapabilityMetadata, WorkerModelSnapshot};

/// Platform-to-Worker request to remove an installed model manifest (and optionally run blob GC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDeleteRequest {
    pub request_id: RequestId,
    pub engine_id: WorkerEngineId,
    pub worker_model_id: WorkerModelId,
    #[serde(default)]
    pub run_gc: bool,
}

/// Worker-to-Platform response for [`ModelDeleteRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDeleteResponse {
    pub request_id: RequestId,
    pub deleted: bool,
    #[serde(default)]
    pub reclaimed_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<TaskError>,
}

/// Platform-to-Worker request to probe a local filesystem path for importable model files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProbeLocalRequest {
    pub request_id: RequestId,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_id: Option<WorkerEngineId>,
}

/// Single candidate model detected during offline local probing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalModelCandidate {
    pub engine_id: WorkerEngineId,
    pub suggested_model_id: WorkerModelId,
    #[serde(default)]
    pub files: Vec<String>,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<ModelCapabilityMetadata>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Worker-to-Platform response for [`ModelProbeLocalRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProbeLocalResponse {
    pub request_id: RequestId,
    #[serde(default)]
    pub candidates: Vec<LocalModelCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<TaskError>,
}

/// Platform-to-Worker request to import local offline model files into worker inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelImportLocalRequest {
    pub request_id: RequestId,
    pub engine_id: WorkerEngineId,
    pub worker_model_id: WorkerModelId,
    #[serde(default)]
    pub source_paths: Vec<String>,
    #[serde(default)]
    pub copy_into_pool: bool,
}

/// Worker-to-Platform response for [`ModelImportLocalRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelImportLocalResponse {
    pub request_id: RequestId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Box<WorkerModelSnapshot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<TaskError>,
}

/// Platform-to-Worker request to sweep unreferenced content-addressed blobs and stale staging directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageGcRequest {
    pub request_id: RequestId,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub prune_stale_staging: bool,
}

/// Worker-to-Platform response for [`StorageGcRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageGcResponse {
    pub request_id: RequestId,
    pub reclaimed_bytes: u64,
    pub removed_blob_count: u64,
    #[serde(default)]
    pub removed_staging_dirs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<TaskError>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{TaskError, TaskErrorCode};
    use crate::ids::{RequestId, WorkerEngineId, WorkerModelId};
    use crate::snapshot::{
        ModelCapabilityMetadata, ModelInstallState, ModelLicenseClass, ModelPurposeKind,
        ModelSourceKind, ModelSourceMetadata, WorkerModelSnapshot,
    };

    #[test]
    fn model_delete_request_and_response_roundtrip_and_defaults() {
        let req = ModelDeleteRequest {
            request_id: RequestId::new("req-del-01"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
            run_gc: true,
        };
        let req_json = serde_json::to_value(&req).unwrap();
        assert_eq!(req_json["run_gc"], true);
        assert_eq!(
            serde_json::from_value::<ModelDeleteRequest>(req_json).unwrap(),
            req
        );

        let minimal_req: ModelDeleteRequest = serde_json::from_value(serde_json::json!({
            "request_id": "req-del-min",
            "engine_id": "audio.cpp",
            "worker_model_id": "local/demo",
            "future_force_flag": true
        }))
        .unwrap();
        assert!(!minimal_req.run_gc);

        let ok_resp = ModelDeleteResponse {
            request_id: RequestId::new("req-del-01"),
            deleted: true,
            reclaimed_bytes: 120_000_000,
            error: None,
        };
        let ok_json = serde_json::to_value(&ok_resp).unwrap();
        assert!(ok_json.get("error").is_none());
        assert_eq!(
            serde_json::from_value::<ModelDeleteResponse>(ok_json).unwrap(),
            ok_resp
        );

        let err_resp: ModelDeleteResponse = serde_json::from_value(serde_json::json!({
            "request_id": "req-del-err",
            "deleted": false,
            "error": {
                "code": "slot_busy",
                "message": "model has active inference handles"
            },
            "extra_diag": "ignored"
        }))
        .unwrap();
        assert!(!err_resp.deleted);
        assert_eq!(err_resp.reclaimed_bytes, 0);
        assert_eq!(err_resp.error.unwrap().code, TaskErrorCode::SlotBusy);
    }

    #[test]
    fn model_probe_local_request_candidate_and_response_roundtrip() {
        let req = ModelProbeLocalRequest {
            request_id: RequestId::new("req-probe-01"),
            path: "/mnt/models/audio".to_owned(),
            engine_id: Some(WorkerEngineId::new("audio.cpp")),
        };
        let req_json = serde_json::to_value(&req).unwrap();
        assert_eq!(
            serde_json::from_value::<ModelProbeLocalRequest>(req_json).unwrap(),
            req
        );

        let minimal_req: ModelProbeLocalRequest = serde_json::from_value(serde_json::json!({
            "request_id": "req-probe-min",
            "path": "/tmp/offline",
            "future_recursive": true
        }))
        .unwrap();
        assert!(minimal_req.engine_id.is_none());

        let resp = ModelProbeLocalResponse {
            request_id: RequestId::new("req-probe-01"),
            candidates: vec![LocalModelCandidate {
                engine_id: WorkerEngineId::new("audio.cpp"),
                suggested_model_id: WorkerModelId::new("local/custom_tts_q8_0"),
                files: vec![
                    "/mnt/models/audio/custom_tts_q8_0.gguf".to_owned(),
                    "/mnt/models/audio/config.json".to_owned(),
                ],
                total_bytes: 84_200_000,
                capabilities: Some(ModelCapabilityMetadata {
                    supported_purposes: vec![ModelPurposeKind::AudioSpeech],
                    supports_streaming: true,
                    languages: vec!["en".to_owned(), "zh".to_owned()],
                    builtin_voices: vec!["default".to_owned()],
                    default_voice: Some("default".to_owned()),
                    sample_rate_hz: Some(24_000),
                    ..ModelCapabilityMetadata::default()
                }),
                warnings: vec!["license metadata not detected".to_owned()],
            }],
            error: None,
        };
        let resp_json = serde_json::to_value(&resp).unwrap();
        assert!(resp_json.get("error").is_none());
        assert_eq!(
            serde_json::from_value::<ModelProbeLocalResponse>(resp_json).unwrap(),
            resp
        );

        let minimal_resp: ModelProbeLocalResponse = serde_json::from_value(serde_json::json!({
            "request_id": "req-probe-err",
            "error": {
                "code": "invalid_input",
                "message": "path does not exist"
            }
        }))
        .unwrap();
        assert!(minimal_resp.candidates.is_empty());
        assert_eq!(
            minimal_resp.error.unwrap().code,
            TaskErrorCode::InvalidInput
        );
    }

    #[test]
    fn model_import_local_request_and_response_roundtrip() {
        let req = ModelImportLocalRequest {
            request_id: RequestId::new("req-import-01"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("local/custom_tts_q8_0"),
            source_paths: vec!["/mnt/models/audio/custom_tts_q8_0.gguf".to_owned()],
            copy_into_pool: true,
        };
        let req_json = serde_json::to_value(&req).unwrap();
        assert_eq!(req_json["copy_into_pool"], true);
        assert_eq!(
            serde_json::from_value::<ModelImportLocalRequest>(req_json).unwrap(),
            req
        );

        let minimal_req: ModelImportLocalRequest = serde_json::from_value(serde_json::json!({
            "request_id": "req-import-min",
            "engine_id": "audio.cpp",
            "worker_model_id": "local/demo",
            "source_paths": ["/tmp/model.gguf"],
            "future_verify_header": true
        }))
        .unwrap();
        assert!(!minimal_req.copy_into_pool);

        let imported = WorkerModelSnapshot {
            engine_id: WorkerEngineId::new("audio.cpp"),
            model_id: WorkerModelId::new("local/custom_tts_q8_0"),
            install_state: ModelInstallState::Ready,
            capabilities: ModelCapabilityMetadata::default(),
            disk_bytes: 84_200_000,
            shared_blob_bytes: Some(0),
            source: Some(ModelSourceMetadata {
                source_kind: ModelSourceKind::Local,
                source_repo: None,
                source_revision: None,
                license_id: None,
                license_class: Some(ModelLicenseClass::Unclear),
                gated: false,
                manifest_digest: Some("sha256:abc123".to_owned()),
            }),
        };
        let ok_resp = ModelImportLocalResponse {
            request_id: RequestId::new("req-import-01"),
            model: Some(Box::new(imported)),
            error: None,
        };
        let ok_json = serde_json::to_value(&ok_resp).unwrap();
        assert!(ok_json.get("error").is_none());
        assert_eq!(
            serde_json::from_value::<ModelImportLocalResponse>(ok_json).unwrap(),
            ok_resp
        );

        let err_resp = ModelImportLocalResponse {
            request_id: RequestId::new("req-import-err"),
            model: None,
            error: Some(TaskError::new(
                TaskErrorCode::InvalidInput,
                "invalid GGUF header magic",
            )),
        };
        let err_json = serde_json::to_value(&err_resp).unwrap();
        assert!(err_json.get("model").is_none());
        assert_eq!(
            serde_json::from_value::<ModelImportLocalResponse>(err_json).unwrap(),
            err_resp
        );
    }

    #[test]
    fn storage_gc_request_and_response_roundtrip_and_defaults() {
        let req = StorageGcRequest {
            request_id: RequestId::new("req-gc-01"),
            dry_run: true,
            prune_stale_staging: true,
        };
        let req_json = serde_json::to_value(&req).unwrap();
        assert_eq!(
            serde_json::from_value::<StorageGcRequest>(req_json).unwrap(),
            req
        );

        let minimal_req: StorageGcRequest = serde_json::from_value(serde_json::json!({
            "request_id": "req-gc-min",
            "future_max_age_secs": 3600
        }))
        .unwrap();
        assert!(!minimal_req.dry_run);
        assert!(!minimal_req.prune_stale_staging);

        let resp = StorageGcResponse {
            request_id: RequestId::new("req-gc-01"),
            reclaimed_bytes: 512_000_000,
            removed_blob_count: 3,
            removed_staging_dirs: 2,
            error: None,
        };
        let resp_json = serde_json::to_value(&resp).unwrap();
        assert!(resp_json.get("error").is_none());
        assert_eq!(
            serde_json::from_value::<StorageGcResponse>(resp_json).unwrap(),
            resp
        );

        let minimal_resp: StorageGcResponse = serde_json::from_value(serde_json::json!({
            "request_id": "req-gc-old-peer",
            "reclaimed_bytes": 1024,
            "removed_blob_count": 1,
            "future_gc_ms": 12
        }))
        .unwrap();
        assert_eq!(minimal_resp.removed_staging_dirs, 0);
        assert!(minimal_resp.error.is_none());
    }
}
