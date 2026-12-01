//! Full node hardware/runtime/model/slot snapshot DTOs (`NodeSnapshot`) and
//! lightweight periodic heartbeat telemetry DTOs (`TelemetrySnapshot`).

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ids::{ComponentId, DeviceId, WorkerEngineId, WorkerModelId};
use crate::state::WorkerCapability;
use crate::version::ProtocolVersion;

/// Compute acceleration backend exposed by a device or supported by an engine runtime.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AcceleratorBackend {
    Cuda,
    Vulkan,
    Metal,
    Cpu,
    /// Future or vendor-specific acceleration backend string.
    Other(String),
}

impl AcceleratorBackend {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Cuda => "cuda",
            Self::Vulkan => "vulkan",
            Self::Metal => "metal",
            Self::Cpu => "cpu",
            Self::Other(value) => value.as_str(),
        }
    }
}

impl fmt::Display for AcceleratorBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for AcceleratorBackend {
    fn from(value: &str) -> Self {
        match value {
            "cuda" => Self::Cuda,
            "vulkan" => Self::Vulkan,
            "metal" => Self::Metal,
            "cpu" => Self::Cpu,
            _ => Self::Other(value.to_owned()),
        }
    }
}

impl From<String> for AcceleratorBackend {
    fn from(value: String) -> Self {
        match value.as_str() {
            "cuda" => Self::Cuda,
            "vulkan" => Self::Vulkan,
            "metal" => Self::Metal,
            "cpu" => Self::Cpu,
            _ => Self::Other(value),
        }
    }
}

impl Serialize for AcceleratorBackend {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AcceleratorBackend {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BackendVisitor;

        impl serde::de::Visitor<'_> for BackendVisitor {
            type Value = AcceleratorBackend;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-empty accelerator backend string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value.trim().is_empty() {
                    return Err(E::custom("accelerator backend must not be empty"));
                }
                Ok(AcceleratorBackend::from(value))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                if value.trim().is_empty() {
                    return Err(E::custom("accelerator backend must not be empty"));
                }
                Ok(AcceleratorBackend::from(value))
            }
        }

        deserializer.deserialize_string(BackendVisitor)
    }
}

/// Static and initial memory inventory for a single compute/GPU device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDeviceSnapshot {
    pub device_id: DeviceId,
    pub vendor: String,
    pub name: String,
    pub backend: AcceleratorBackend,
    pub total_vram_bytes: u64,
    pub free_vram_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_version: Option<String>,
    #[serde(default)]
    pub unified_memory: bool,
}

/// Disk capacity snapshot for the worker's runtime root and optional state directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageSnapshot {
    pub runtime_root_total_bytes: u64,
    pub runtime_root_available_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir_available_bytes: Option<u64>,
}

/// Full host hardware inventory reported in `NodeSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareSnapshot {
    pub os: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    pub cpu_model: String,
    pub cpu_cores: u32,
    pub total_memory_bytes: u64,
    pub available_memory_bytes: u64,
    #[serde(default)]
    pub gpu_devices: Vec<GpuDeviceSnapshot>,
    pub storage: StorageSnapshot,
}

/// Installed pluggable worker runtime component snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledComponentSnapshot {
    pub component_id: ComponentId,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default)]
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
}

/// Installed upstream native engine dynamic library inventory (for example `libaudiocpp`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledEngineRuntimeSnapshot {
    pub engine_id: WorkerEngineId,
    pub version: String,
    pub variant: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    #[serde(default)]
    pub supported_backends: Vec<AcceleratorBackend>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
}

/// Worker software, protocol, feature, component, and engine runtime inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSnapshot {
    pub worker_software_version: String,
    pub protocol_version: ProtocolVersion,
    #[serde(default)]
    pub supported_features: Vec<String>,
    #[serde(default)]
    pub installed_components: Vec<InstalledComponentSnapshot>,
    #[serde(default)]
    pub installed_engines: Vec<InstalledEngineRuntimeSnapshot>,
}

/// Readiness state of an installed model on a worker node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelInstallState {
    Ready,
    Unavailable,
}

/// Provenance source kind of an installed worker model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSourceKind {
    EngineSpec,
    #[serde(rename = "hf")]
    HuggingFace,
    #[serde(rename = "modelscope")]
    ModelScope,
    Local,
    #[serde(other)]
    Unknown,
}

/// High-level license classification metadata for an installed worker model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLicenseClass {
    CommercialAllowed,
    Conditional,
    NonCommercial,
    Unclear,
    #[serde(other)]
    Unknown,
}

/// Open purpose tag describing what task families a worker model serves.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModelPurposeKind {
    AudioSpeech,
    AudioTranscription,
    ImageGeneration,
    MediaPreprocess,
    /// Future or extension model purpose string.
    Other(String),
}

impl ModelPurposeKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::AudioSpeech => "audio_speech",
            Self::AudioTranscription => "audio_transcription",
            Self::ImageGeneration => "image_generation",
            Self::MediaPreprocess => "media_preprocess",
            Self::Other(value) => value.as_str(),
        }
    }
}

impl fmt::Display for ModelPurposeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for ModelPurposeKind {
    fn from(value: &str) -> Self {
        match value {
            "audio_speech" => Self::AudioSpeech,
            "audio_transcription" => Self::AudioTranscription,
            "image_generation" => Self::ImageGeneration,
            "media_preprocess" => Self::MediaPreprocess,
            _ => Self::Other(value.to_owned()),
        }
    }
}

impl From<String> for ModelPurposeKind {
    fn from(value: String) -> Self {
        match value.as_str() {
            "audio_speech" => Self::AudioSpeech,
            "audio_transcription" => Self::AudioTranscription,
            "image_generation" => Self::ImageGeneration,
            "media_preprocess" => Self::MediaPreprocess,
            _ => Self::Other(value),
        }
    }
}

impl Serialize for ModelPurposeKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ModelPurposeKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PurposeVisitor;

        impl serde::de::Visitor<'_> for PurposeVisitor {
            type Value = ModelPurposeKind;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-empty model purpose string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value.trim().is_empty() {
                    return Err(E::custom("model purpose must not be empty"));
                }
                Ok(ModelPurposeKind::from(value))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                if value.trim().is_empty() {
                    return Err(E::custom("model purpose must not be empty"));
                }
                Ok(ModelPurposeKind::from(value))
            }
        }

        deserializer.deserialize_string(PurposeVisitor)
    }
}

/// Read-only capability and resource metadata advertised for a worker model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilityMetadata {
    #[serde(default)]
    pub supported_purposes: Vec<ModelPurposeKind>,
    #[serde(default)]
    pub supports_streaming: bool,
    #[serde(default)]
    pub supports_timestamps: bool,
    #[serde(default)]
    pub supports_word_timestamps: bool,
    #[serde(default)]
    pub supports_diarization: bool,
    #[serde(default)]
    pub supports_instructions: bool,
    #[serde(default)]
    pub supports_speed: bool,
    #[serde(default)]
    pub supports_logprobs: bool,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub builtin_voices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_voice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate_hz: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_vram_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<serde_json::Value>,
}

/// Source provenance and license metadata for an installed worker model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSourceMetadata {
    pub source_kind: ModelSourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_class: Option<ModelLicenseClass>,
    #[serde(default)]
    pub gated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<String>,
}

/// Read-only snapshot of a model installed on a worker node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerModelSnapshot {
    pub engine_id: WorkerEngineId,
    pub model_id: WorkerModelId,
    pub install_state: ModelInstallState,
    #[serde(default)]
    pub capabilities: ModelCapabilityMetadata,
    #[serde(default)]
    pub disk_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_blob_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ModelSourceMetadata>,
}

/// Concurrency slot and warm-model occupancy snapshot at capability/engine granularity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitySlot {
    pub capability: WorkerCapability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_id: Option<WorkerEngineId>,
    pub total_slots: u32,
    pub used_slots: u32,
    pub available_slots: u32,
    #[serde(default)]
    pub loaded_models: Vec<WorkerModelId>,
}

/// Complete worker node inventory reported during `Hello` handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSnapshot {
    pub hardware: HardwareSnapshot,
    pub runtime: RuntimeSnapshot,
    #[serde(default)]
    pub models: Vec<WorkerModelSnapshot>,
    #[serde(default)]
    pub capability_slots: Vec<CapabilitySlot>,
    #[serde(default)]
    pub available_capabilities: Vec<WorkerCapability>,
}

/// Real-time dynamic VRAM and load telemetry for a single GPU device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDeviceTelemetry {
    pub device_id: DeviceId,
    pub used_vram_bytes: u64,
    pub free_vram_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature_celsius: Option<i16>,
}

/// Lightweight dynamic telemetry carried by periodic `Heartbeat` messages.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    #[serde(default)]
    pub gpu_devices: Vec<GpuDeviceTelemetry>,
    #[serde(default)]
    pub active_tasks: u32,
    #[serde(default)]
    pub queued_tasks: u32,
    #[serde(default)]
    pub active_downloads: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_root_available_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_memory_bytes: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::{
        COMPONENT_ID_ENGINE_AUDIO, ENGINE_ID_AUDIO_CPP, FEATURE_BINARY_STREAMS,
        FEATURE_MODEL_DOWNLOAD, FEATURE_TRANSFER_GRANTS,
    };
    use crate::ids::{ComponentId, DeviceId, WorkerEngineId, WorkerModelId};
    use crate::state::WorkerCapability;
    use crate::version::ProtocolVersion;

    #[test]
    fn accelerator_backend_flat_string_roundtrip_canonicalization_and_rejection() {
        let cases = [
            (AcceleratorBackend::Cuda, "cuda"),
            (AcceleratorBackend::Vulkan, "vulkan"),
            (AcceleratorBackend::Metal, "metal"),
            (AcceleratorBackend::Cpu, "cpu"),
            (AcceleratorBackend::Other("rocm".to_owned()), "rocm"),
            (AcceleratorBackend::Other("directml".to_owned()), "directml"),
        ];

        for (variant, wire) in cases {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(variant.to_string(), wire);
            assert_eq!(AcceleratorBackend::from(wire), variant);
            assert_eq!(AcceleratorBackend::from(wire.to_owned()), variant);

            let json = serde_json::to_string(&variant).unwrap();
            assert_eq!(json, format!("\"{wire}\""));
            assert_eq!(
                serde_json::from_str::<AcceleratorBackend>(&json).unwrap(),
                variant
            );
        }

        assert!(serde_json::from_str::<AcceleratorBackend>(r#""""#).is_err());
        assert!(serde_json::from_str::<AcceleratorBackend>(r#""   ""#).is_err());
        assert!(serde_json::from_str::<AcceleratorBackend>(r#""\t\n""#).is_err());
    }

    #[test]
    fn model_purpose_kind_flat_string_roundtrip_canonicalization_and_rejection() {
        let cases = [
            (ModelPurposeKind::AudioSpeech, "audio_speech"),
            (ModelPurposeKind::AudioTranscription, "audio_transcription"),
            (ModelPurposeKind::ImageGeneration, "image_generation"),
            (ModelPurposeKind::MediaPreprocess, "media_preprocess"),
            (
                ModelPurposeKind::Other("audio_embedding".to_owned()),
                "audio_embedding",
            ),
        ];

        for (variant, wire) in cases {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(variant.to_string(), wire);
            assert_eq!(ModelPurposeKind::from(wire), variant);
            assert_eq!(ModelPurposeKind::from(wire.to_owned()), variant);

            let json = serde_json::to_string(&variant).unwrap();
            assert_eq!(json, format!("\"{wire}\""));
            assert_eq!(
                serde_json::from_str::<ModelPurposeKind>(&json).unwrap(),
                variant
            );
        }

        assert!(serde_json::from_str::<ModelPurposeKind>(r#""""#).is_err());
        assert!(serde_json::from_str::<ModelPurposeKind>(r#""  ""#).is_err());
    }

    #[test]
    fn model_install_state_source_kind_and_license_class_roundtrip_and_unknown_fallback() {
        for (variant, expected) in [
            (ModelInstallState::Ready, r#""ready""#),
            (ModelInstallState::Unavailable, r#""unavailable""#),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), expected);
            assert_eq!(
                serde_json::from_str::<ModelInstallState>(expected).unwrap(),
                variant
            );
        }

        for (variant, expected) in [
            (ModelSourceKind::EngineSpec, r#""engine_spec""#),
            (ModelSourceKind::HuggingFace, r#""hf""#),
            (ModelSourceKind::ModelScope, r#""modelscope""#),
            (ModelSourceKind::Local, r#""local""#),
            (ModelSourceKind::Unknown, r#""unknown""#),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), expected);
            assert_eq!(
                serde_json::from_str::<ModelSourceKind>(expected).unwrap(),
                variant
            );
        }
        assert_eq!(
            serde_json::from_str::<ModelSourceKind>(r#""private_mirror_v2""#).unwrap(),
            ModelSourceKind::Unknown
        );

        for (variant, expected) in [
            (
                ModelLicenseClass::CommercialAllowed,
                r#""commercial_allowed""#,
            ),
            (ModelLicenseClass::Conditional, r#""conditional""#),
            (ModelLicenseClass::NonCommercial, r#""non_commercial""#),
            (ModelLicenseClass::Unclear, r#""unclear""#),
            (ModelLicenseClass::Unknown, r#""unknown""#),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), expected);
            assert_eq!(
                serde_json::from_str::<ModelLicenseClass>(expected).unwrap(),
                variant
            );
        }
        assert_eq!(
            serde_json::from_str::<ModelLicenseClass>(r#""future_license_tier""#).unwrap(),
            ModelLicenseClass::Unknown
        );
    }

    #[test]
    fn node_snapshot_minimal_cpu_only_defaults_and_forward_compat() {
        let minimal_wire = serde_json::json!({
            "hardware": {
                "os": "linux",
                "arch": "aarch64",
                "cpu_model": "ARM Neoverse N2",
                "cpu_cores": 8,
                "total_memory_bytes": 17_179_869_184_u64,
                "available_memory_bytes": 12_884_901_888_u64,
                "storage": {
                    "runtime_root_total_bytes": 100_000_000_000_u64,
                    "runtime_root_available_bytes": 80_000_000_000_u64,
                    "future_storage_metric": 1
                },
                "future_hw_flag": true
            },
            "runtime": {
                "worker_software_version": "0.1.0",
                "protocol_version": { "major": 1, "minor": 0 },
                "future_runtime_note": "ok"
            },
            "future_top_level_field": "ignored"
        });

        let snapshot: NodeSnapshot = serde_json::from_value(minimal_wire).unwrap();
        assert_eq!(snapshot.hardware.hostname, None);
        assert!(snapshot.hardware.gpu_devices.is_empty());
        assert_eq!(snapshot.hardware.storage.state_dir_available_bytes, None);
        assert!(snapshot.runtime.supported_features.is_empty());
        assert!(snapshot.runtime.installed_components.is_empty());
        assert!(snapshot.runtime.installed_engines.is_empty());
        assert!(snapshot.models.is_empty());
        assert!(snapshot.capability_slots.is_empty());
        assert!(snapshot.available_capabilities.is_empty());

        let reserialized = serde_json::to_value(&snapshot).unwrap();
        assert!(reserialized["hardware"].get("hostname").is_none());
        assert!(
            reserialized["hardware"]["storage"]
                .get("state_dir_available_bytes")
                .is_none()
        );
        assert_eq!(
            serde_json::from_value::<NodeSnapshot>(reserialized).unwrap(),
            snapshot
        );

        // Minimal WorkerModelSnapshot defaults capability metadata and disk_bytes.
        let minimal_model: WorkerModelSnapshot = serde_json::from_value(serde_json::json!({
            "engine_id": ENGINE_ID_AUDIO_CPP,
            "model_id": "local/demo_voice",
            "install_state": "ready",
            "future_model_field": 123
        }))
        .unwrap();
        assert_eq!(
            minimal_model.capabilities,
            ModelCapabilityMetadata::default()
        );
        assert_eq!(minimal_model.disk_bytes, 0);
        assert_eq!(minimal_model.shared_blob_bytes, None);
        assert_eq!(minimal_model.source, None);
    }

    #[test]
    fn node_snapshot_multi_gpu_multi_model_full_roundtrip() {
        let snapshot = NodeSnapshot {
            hardware: HardwareSnapshot {
                os: "linux".to_owned(),
                arch: "x86_64".to_owned(),
                hostname: Some("worker-gpu-cluster-03".to_owned()),
                cpu_model: "AMD EPYC 9354P".to_owned(),
                cpu_cores: 32,
                total_memory_bytes: 137_438_953_472,
                available_memory_bytes: 100_000_000_000,
                gpu_devices: vec![
                    GpuDeviceSnapshot {
                        device_id: DeviceId::new("cuda:0"),
                        vendor: "NVIDIA".to_owned(),
                        name: "RTX 4090".to_owned(),
                        backend: AcceleratorBackend::Cuda,
                        total_vram_bytes: 25_769_803_776,
                        free_vram_bytes: 22_000_000_000,
                        driver_version: Some("560.35.03".to_owned()),
                        unified_memory: false,
                    },
                    GpuDeviceSnapshot {
                        device_id: DeviceId::new("vulkan:0"),
                        vendor: "AMD".to_owned(),
                        name: "Radeon Pro W7900".to_owned(),
                        backend: AcceleratorBackend::Vulkan,
                        total_vram_bytes: 51_539_607_552,
                        free_vram_bytes: 49_000_000_000,
                        driver_version: Some("24.20".to_owned()),
                        unified_memory: false,
                    },
                    GpuDeviceSnapshot {
                        device_id: DeviceId::new("rocm:0"),
                        vendor: "AMD".to_owned(),
                        name: "Instinct MI300A".to_owned(),
                        backend: AcceleratorBackend::Other("rocm".to_owned()),
                        total_vram_bytes: 137_438_953_472,
                        free_vram_bytes: 130_000_000_000,
                        driver_version: None,
                        unified_memory: true,
                    },
                ],
                storage: StorageSnapshot {
                    runtime_root_total_bytes: 2_000_000_000_000,
                    runtime_root_available_bytes: 1_450_000_000_000,
                    state_dir_available_bytes: Some(500_000_000_000),
                },
            },
            runtime: RuntimeSnapshot {
                worker_software_version: "1.0.0".to_owned(),
                protocol_version: ProtocolVersion::CURRENT,
                supported_features: vec![
                    FEATURE_BINARY_STREAMS.to_owned(),
                    FEATURE_TRANSFER_GRANTS.to_owned(),
                    FEATURE_MODEL_DOWNLOAD.to_owned(),
                ],
                installed_components: vec![InstalledComponentSnapshot {
                    component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
                    version: "0.4.2".to_owned(),
                    variant: Some("cuda12".to_owned()),
                    active: true,
                    disk_bytes: Some(256_000_000),
                }],
                installed_engines: vec![InstalledEngineRuntimeSnapshot {
                    engine_id: WorkerEngineId::new(ENGINE_ID_AUDIO_CPP),
                    version: "0.4.2".to_owned(),
                    variant: "cuda12".to_owned(),
                    abi_version: Some("1.0".to_owned()),
                    source_sha256: Some(
                        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                            .to_owned(),
                    ),
                    supported_backends: vec![
                        AcceleratorBackend::Cuda,
                        AcceleratorBackend::Vulkan,
                        AcceleratorBackend::Cpu,
                    ],
                    disk_bytes: Some(180_000_000),
                }],
            },
            models: vec![
                WorkerModelSnapshot {
                    engine_id: WorkerEngineId::new(ENGINE_ID_AUDIO_CPP),
                    model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
                    install_state: ModelInstallState::Ready,
                    capabilities: ModelCapabilityMetadata {
                        supported_purposes: vec![ModelPurposeKind::AudioSpeech],
                        supports_streaming: true,
                        supports_timestamps: false,
                        supports_word_timestamps: false,
                        supports_diarization: false,
                        supports_instructions: false,
                        supports_speed: true,
                        supports_logprobs: false,
                        languages: vec!["en".to_owned(), "zh".to_owned()],
                        builtin_voices: vec!["af_heart".to_owned(), "zm_yunxi".to_owned()],
                        default_voice: Some("af_heart".to_owned()),
                        sample_rate_hz: Some(24_000),
                        estimated_vram_bytes: Some(640_000_000),
                        extra: Some(serde_json::json!({ "quant": "q8_0" })),
                    },
                    disk_bytes: 168_000_000,
                    shared_blob_bytes: Some(160_000_000),
                    source: Some(ModelSourceMetadata {
                        source_kind: ModelSourceKind::HuggingFace,
                        source_repo: Some("hexgrad/Kokoro-82M".to_owned()),
                        source_revision: Some("main".to_owned()),
                        license_id: Some("Apache-2.0".to_owned()),
                        license_class: Some(ModelLicenseClass::CommercialAllowed),
                        gated: false,
                        manifest_digest: Some("sha256:abcdef123456".to_owned()),
                    }),
                },
                WorkerModelSnapshot {
                    engine_id: WorkerEngineId::new(ENGINE_ID_AUDIO_CPP),
                    model_id: WorkerModelId::new("ms/example-org/whisper-turbo@q5"),
                    install_state: ModelInstallState::Unavailable,
                    capabilities: ModelCapabilityMetadata {
                        supported_purposes: vec![
                            ModelPurposeKind::AudioTranscription,
                            ModelPurposeKind::Other("audio_translation".to_owned()),
                        ],
                        supports_streaming: true,
                        supports_timestamps: true,
                        supports_word_timestamps: true,
                        supports_diarization: true,
                        supports_instructions: true,
                        supports_speed: false,
                        supports_logprobs: true,
                        languages: vec!["en".to_owned(), "ja".to_owned(), "zh".to_owned()],
                        builtin_voices: Vec::new(),
                        default_voice: None,
                        sample_rate_hz: Some(16_000),
                        estimated_vram_bytes: Some(2_400_000_000),
                        extra: None,
                    },
                    disk_bytes: 950_000_000,
                    shared_blob_bytes: None,
                    source: Some(ModelSourceMetadata {
                        source_kind: ModelSourceKind::ModelScope,
                        source_repo: Some("example-org/whisper-turbo".to_owned()),
                        source_revision: Some("v1.1".to_owned()),
                        license_id: Some("MIT".to_owned()),
                        license_class: Some(ModelLicenseClass::Conditional),
                        gated: true,
                        manifest_digest: None,
                    }),
                },
            ],
            capability_slots: vec![
                CapabilitySlot {
                    capability: WorkerCapability::Tts,
                    engine_id: Some(WorkerEngineId::new(ENGINE_ID_AUDIO_CPP)),
                    total_slots: 4,
                    used_slots: 1,
                    available_slots: 3,
                    loaded_models: vec![WorkerModelId::new("audiocpp/kokoro_82m_q8_0")],
                },
                CapabilitySlot {
                    capability: WorkerCapability::Custom("vendor.custom.v1".to_owned()),
                    engine_id: None,
                    total_slots: 2,
                    used_slots: 0,
                    available_slots: 2,
                    loaded_models: Vec::new(),
                },
            ],
            available_capabilities: vec![
                WorkerCapability::Tts,
                WorkerCapability::Stt,
                WorkerCapability::Custom("vendor.custom.v1".to_owned()),
            ],
        };

        let wire = serde_json::to_string(&snapshot).unwrap();
        let parsed: NodeSnapshot = serde_json::from_str(&wire).unwrap();
        assert_eq!(parsed, snapshot);
    }

    #[test]
    fn telemetry_snapshot_lightweight_roundtrip_defaults_and_forward_compat() {
        let default_telemetry = TelemetrySnapshot::default();
        let default_json = serde_json::to_value(&default_telemetry).unwrap();
        assert!(default_json.get("runtime_root_available_bytes").is_none());
        assert!(default_json.get("available_memory_bytes").is_none());
        assert_eq!(
            serde_json::from_value::<TelemetrySnapshot>(serde_json::json!({})).unwrap(),
            default_telemetry
        );

        let active = TelemetrySnapshot {
            gpu_devices: vec![
                GpuDeviceTelemetry {
                    device_id: DeviceId::new("cuda:0"),
                    used_vram_bytes: 4_294_967_296,
                    free_vram_bytes: 21_474_836_480,
                    utilization_percent: Some(67),
                    temperature_celsius: Some(61),
                },
                GpuDeviceTelemetry {
                    device_id: DeviceId::new("cuda:1"),
                    used_vram_bytes: 512_000_000,
                    free_vram_bytes: 25_257_803_776,
                    utilization_percent: None,
                    temperature_celsius: None,
                },
            ],
            active_tasks: 3,
            queued_tasks: 5,
            active_downloads: 1,
            runtime_root_available_bytes: Some(1_200_000_000_000),
            available_memory_bytes: Some(64_000_000_000),
        };

        let wire = serde_json::to_value(&active).unwrap();
        // Lightweight heartbeat telemetry MUST NOT carry static inventory sections.
        assert!(wire.get("hardware").is_none());
        assert!(wire.get("runtime").is_none());
        assert!(wire.get("models").is_none());
        assert!(wire.get("capability_slots").is_none());
        assert!(wire["gpu_devices"][1].get("utilization_percent").is_none());
        assert!(wire["gpu_devices"][1].get("temperature_celsius").is_none());

        assert_eq!(
            serde_json::from_value::<TelemetrySnapshot>(wire).unwrap(),
            active
        );

        let future_wire = serde_json::json!({
            "gpu_devices": [{
                "device_id": "metal:0",
                "used_vram_bytes": 1024,
                "free_vram_bytes": 8192,
                "future_power_watts": 45
            }],
            "active_tasks": 1,
            "future_metric": "ok"
        });
        let parsed: TelemetrySnapshot = serde_json::from_value(future_wire).unwrap();
        assert_eq!(parsed.gpu_devices.len(), 1);
        assert_eq!(parsed.active_tasks, 1);
        assert_eq!(parsed.queued_tasks, 0);
        assert_eq!(parsed.active_downloads, 0);
    }
}
