//! Runtime pluggable component and native engine lifecycle messages
//! (`ComponentPreflight`, `ComponentPreflightResult`, `ComponentInstall`,
//! `ComponentUninstall`, `ComponentProgress`, `ComponentFinished`).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::TaskError;
use crate::ids::{ComponentId, JobId, RequestId};
use crate::secret::RedactedSecret;
use crate::snapshot::{
    AcceleratorBackend, InstalledComponentSnapshot, InstalledEngineRuntimeSnapshot,
};
use crate::transfer::{RedactedUrlListDebug, TransferGrant, redact_url};

/// Drain behavior applied when replacing or removing an active runtime component.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ComponentDrainMode {
    #[default]
    Graceful,
    Force,
}

impl ComponentDrainMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Graceful => "graceful",
            Self::Force => "force",
        }
    }
}

impl fmt::Display for ComponentDrainMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Diagnostic severity reported for an individual component preflight check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightSeverity {
    Ok,
    Warning,
    Error,
}

impl PreflightSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for PreflightSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Single host environment, disk, ABI, or backend preflight finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightCheck {
    pub code: String,
    pub severity: PreflightSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

/// Platform-to-Worker preflight probe prior to installing or upgrading a component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentPreflight {
    pub request_id: RequestId,
    pub component_id: ComponentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_disk_bytes: Option<u64>,
}

/// Worker-to-Platform preflight report covering OS/Arch, disk capacity,
/// detected acceleration backends, and structured remediation checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentPreflightResult {
    pub request_id: RequestId,
    pub component_id: ComponentId,
    pub passed: bool,
    pub os: String,
    pub arch: String,
    pub available_disk_bytes: u64,
    #[serde(default)]
    pub detected_backends: Vec<AcceleratorBackend>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_variant: Option<String>,
    #[serde(default)]
    pub checks: Vec<PreflightCheck>,
}

/// Companion artifact bundle required alongside a [`ComponentInstallSource::UpstreamRelease`]
/// package.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamCompanionArchive {
    #[serde(default)]
    pub download_urls: Vec<String>,
    pub expected_sha256: String,
}

impl fmt::Debug for UpstreamCompanionArchive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamCompanionArchive")
            .field("download_urls", &RedactedUrlListDebug(&self.download_urls))
            .field("expected_sha256", &self.expected_sha256)
            .finish()
    }
}

/// Extensible installation source descriptor for runtime components and
/// third-party native engine packages.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ComponentInstallSource {
    /// Official Minisign-verified release manifest and detached `.minisig` signature.
    OfficialSignedManifest {
        manifest_url: String,
        signature_url: String,
        #[serde(default)]
        mirror_urls: Vec<String>,
    },
    /// Upstream third-party release archive verified by SHA-256 and optional ABI major,
    /// with optional companion archive and redacted acceleration credential.
    UpstreamRelease {
        #[serde(default)]
        download_urls: Vec<String>,
        expected_sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        companion: Option<UpstreamCompanionArchive>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_abi_major: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accelerator_credential: Option<RedactedSecret>,
    },
    /// Air-gapped or operator-staged local filesystem artifact.
    LocalOfflinePath {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_sha256: Option<String>,
    },
    /// Platform-brokered temporary transfer download grant.
    TransferGrant { grant: Box<TransferGrant> },
}

impl fmt::Debug for ComponentInstallSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OfficialSignedManifest {
                manifest_url,
                signature_url,
                mirror_urls,
            } => f
                .debug_struct("OfficialSignedManifest")
                .field("manifest_url", &redact_url(manifest_url))
                .field("signature_url", &redact_url(signature_url))
                .field("mirror_urls", &RedactedUrlListDebug(mirror_urls))
                .finish(),
            Self::UpstreamRelease {
                download_urls,
                expected_sha256,
                companion,
                expected_abi_major,
                accelerator_credential,
            } => f
                .debug_struct("UpstreamRelease")
                .field("download_urls", &RedactedUrlListDebug(download_urls))
                .field("expected_sha256", expected_sha256)
                .field("companion", companion)
                .field("expected_abi_major", expected_abi_major)
                .field("accelerator_credential", accelerator_credential)
                .finish(),
            Self::LocalOfflinePath {
                path,
                signature_path,
                expected_sha256,
            } => f
                .debug_struct("LocalOfflinePath")
                .field("path", path)
                .field("signature_path", signature_path)
                .field("expected_sha256", expected_sha256)
                .finish(),
            Self::TransferGrant { grant } => f
                .debug_struct("TransferGrant")
                .field("grant", grant)
                .finish(),
        }
    }
}

/// Platform-to-Worker directive to install or hot-upgrade a component or engine runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentInstall {
    pub job_id: JobId,
    pub component_id: ComponentId,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    pub source: ComponentInstallSource,
    #[serde(default)]
    pub drain_mode: ComponentDrainMode,
}

/// Platform-to-Worker directive to remove an installed component or engine runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentUninstall {
    pub job_id: JobId,
    pub component_id: ComponentId,
    #[serde(default)]
    pub drain_mode: ComponentDrainMode,
}

/// Lifecycle phase reported inside [`ComponentProgress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentProgressStage {
    Preflight,
    Downloading,
    Verifying,
    Extracting,
    Draining,
    Activating,
    Uninstalling,
    #[serde(other)]
    Unknown,
}

impl ComponentProgressStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preflight => "preflight",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Extracting => "extracting",
            Self::Draining => "draining",
            Self::Activating => "activating",
            Self::Uninstalling => "uninstalling",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for ComponentProgressStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Worker-to-Platform progress report for a component install/uninstall job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentProgress {
    pub job_id: JobId,
    pub component_id: ComponentId,
    pub stage: ComponentProgressStage,
    #[serde(default)]
    pub downloaded_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Terminal outcome reported inside [`ComponentFinished`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ComponentOutcome {
    Installed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        component: Option<InstalledComponentSnapshot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<InstalledEngineRuntimeSnapshot>,
    },
    Uninstalled,
    Failed {
        error: TaskError,
    },
    Cancelled,
}

/// Worker-to-Platform terminal completion message for a component lifecycle job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentFinished {
    pub job_id: JobId,
    pub component_id: ComponentId,
    pub outcome: ComponentOutcome,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::constants::{COMPONENT_ID_ENGINE_AUDIO, ENGINE_ID_AUDIO_CPP};
    use crate::error::TaskErrorCode;
    use crate::ids::WorkerEngineId;
    use crate::secret::REDACTED_PLACEHOLDER;
    use crate::transfer::{TransferAuthMode, TransferMethod};

    #[test]
    fn component_enums_roundtrip_and_unknown_stage_fallback() {
        assert_eq!(ComponentDrainMode::default(), ComponentDrainMode::Graceful);
        for (variant, expected) in [
            (ComponentDrainMode::Graceful, "graceful"),
            (ComponentDrainMode::Force, "force"),
        ] {
            let val = serde_json::to_value(variant).unwrap();
            assert_eq!(val, json!(expected));
            assert_eq!(variant.as_str(), expected);
            assert_eq!(variant.to_string(), expected);
            assert_eq!(
                serde_json::from_value::<ComponentDrainMode>(val).unwrap(),
                variant
            );
        }

        for (variant, expected) in [
            (PreflightSeverity::Ok, "ok"),
            (PreflightSeverity::Warning, "warning"),
            (PreflightSeverity::Error, "error"),
        ] {
            let val = serde_json::to_value(variant).unwrap();
            assert_eq!(val, json!(expected));
            assert_eq!(variant.as_str(), expected);
            assert_eq!(variant.to_string(), expected);
            assert_eq!(
                serde_json::from_value::<PreflightSeverity>(val).unwrap(),
                variant
            );
        }

        for (variant, expected) in [
            (ComponentProgressStage::Preflight, "preflight"),
            (ComponentProgressStage::Downloading, "downloading"),
            (ComponentProgressStage::Verifying, "verifying"),
            (ComponentProgressStage::Extracting, "extracting"),
            (ComponentProgressStage::Draining, "draining"),
            (ComponentProgressStage::Activating, "activating"),
            (ComponentProgressStage::Uninstalling, "uninstalling"),
        ] {
            let val = serde_json::to_value(variant).unwrap();
            assert_eq!(val, json!(expected));
            assert_eq!(variant.as_str(), expected);
            assert_eq!(variant.to_string(), expected);
            assert_eq!(
                serde_json::from_value::<ComponentProgressStage>(val).unwrap(),
                variant
            );
        }

        assert_eq!(
            serde_json::from_value::<ComponentProgressStage>(json!("rolling_back")).unwrap(),
            ComponentProgressStage::Unknown
        );
    }

    #[test]
    fn component_preflight_request_and_result_roundtrip() {
        let req = ComponentPreflight {
            request_id: RequestId::new("req_preflight_1"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            variant: Some("cuda-12".to_owned()),
            version: Some("0.9.1".to_owned()),
            required_disk_bytes: Some(512 * 1024 * 1024),
        };
        let req_val = serde_json::to_value(&req).unwrap();
        assert_eq!(
            serde_json::from_value::<ComponentPreflight>(req_val).unwrap(),
            req
        );

        let res = ComponentPreflightResult {
            request_id: RequestId::new("req_preflight_1"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            passed: true,
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
            available_disk_bytes: 20 * 1024 * 1024 * 1024,
            detected_backends: vec![AcceleratorBackend::Cuda, AcceleratorBackend::Cpu],
            recommended_variant: Some("cuda-12".to_owned()),
            checks: vec![
                PreflightCheck {
                    code: "disk_space".to_owned(),
                    severity: PreflightSeverity::Ok,
                    message: "20 GiB free on runtime root".to_owned(),
                    remediation: None,
                },
                PreflightCheck {
                    code: "cuda_driver".to_owned(),
                    severity: PreflightSeverity::Warning,
                    message: "Driver slightly older than recommended".to_owned(),
                    remediation: Some("Upgrade NVIDIA driver to >= 550".to_owned()),
                },
            ],
        };
        let res_val = serde_json::to_value(&res).unwrap();
        assert_eq!(res_val["passed"], json!(true));
        assert_eq!(res_val["checks"][1]["severity"], json!("warning"));
        assert_eq!(
            serde_json::from_value::<ComponentPreflightResult>(res_val).unwrap(),
            res
        );
    }

    #[test]
    fn component_install_all_sources_and_uninstall_roundtrip() {
        let official = ComponentInstall {
            job_id: JobId::new("job_comp_1"),
            component_id: ComponentId::new("runtime-core-addon"),
            version: "1.2.0".to_owned(),
            variant: Some("linux-x86_64".to_owned()),
            source: ComponentInstallSource::OfficialSignedManifest {
                manifest_url: "https://updates.example.com/releases/1.2.0/manifest.json".to_owned(),
                signature_url: "https://updates.example.com/releases/1.2.0/manifest.json.minisig"
                    .to_owned(),
                mirror_urls: vec![
                    "https://mirror-cn.example.com/releases/1.2.0/manifest.json".to_owned(),
                ],
            },
            drain_mode: ComponentDrainMode::Graceful,
        };
        let official_val = serde_json::to_value(&official).unwrap();
        assert_eq!(
            official_val["source"]["kind"],
            json!("official_signed_manifest")
        );
        assert_eq!(official_val["drain_mode"], json!("graceful"));
        assert_eq!(
            serde_json::from_value::<ComponentInstall>(official_val).unwrap(),
            official
        );

        let upstream = ComponentInstall {
            job_id: JobId::new("job_comp_2"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            version: "0.9.1".to_owned(),
            variant: Some("cuda-12".to_owned()),
            source: ComponentInstallSource::UpstreamRelease {
                download_urls: vec![
                    "https://github.com/0xShug0/audio.cpp/releases/download/v0.9.1/libaudiocpp.tar.gz"
                        .to_owned(),
                ],
                expected_sha256: "deadbeef".repeat(8),
                companion: Some(UpstreamCompanionArchive {
                    download_urls: vec![
                        "https://updates.example.com/audio-cpp/v0.9.1/specs-bundle.json"
                            .to_owned(),
                    ],
                    expected_sha256: "cafebabe".repeat(8),
                }),
                expected_abi_major: Some(1),
                accelerator_credential: Some(RedactedSecret::new(
                    "STRAVIA2.accel_payload_secret.accel_sig_secret",
                )),
            },
            drain_mode: ComponentDrainMode::Force,
        };
        let upstream_val = serde_json::to_value(&upstream).unwrap();
        assert_eq!(upstream_val["source"]["kind"], json!("upstream_release"));
        assert_eq!(upstream_val["drain_mode"], json!("force"));
        assert_eq!(
            serde_json::from_value::<ComponentInstall>(upstream_val).unwrap(),
            upstream
        );

        let offline = ComponentInstall {
            job_id: JobId::new("job_comp_3"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            version: "0.9.1".to_owned(),
            variant: None,
            source: ComponentInstallSource::LocalOfflinePath {
                path: "/opt/stravia/offline/libaudiocpp-0.9.1.tar.gz".to_owned(),
                signature_path: Some(
                    "/opt/stravia/offline/libaudiocpp-0.9.1.tar.gz.minisig".to_owned(),
                ),
                expected_sha256: Some("01234567".repeat(8)),
            },
            drain_mode: ComponentDrainMode::Graceful,
        };
        let offline_val = serde_json::to_value(&offline).unwrap();
        assert_eq!(offline_val["source"]["kind"], json!("local_offline_path"));
        assert_eq!(
            serde_json::from_value::<ComponentInstall>(offline_val).unwrap(),
            offline
        );

        let transfer = ComponentInstall {
            job_id: JobId::new("job_comp_4"),
            component_id: ComponentId::new("runtime-core-addon"),
            version: "1.2.0".to_owned(),
            variant: None,
            source: ComponentInstallSource::TransferGrant {
                grant: Box::new(TransferGrant {
                    url: "/worker/v1/transfers/component_grant_secret_tok".to_owned(),
                    method: TransferMethod::Get,
                    auth_mode: TransferAuthMode::WorkerBearer,
                    expires_in_ms: 900_000,
                    expires_at_unix_ms: None,
                    expected_sha256: Some("89abcdef".repeat(8)),
                    max_bytes: Some(104_857_600),
                    allowed_mime_prefixes: vec!["application/gzip".to_owned()],
                }),
            },
            drain_mode: ComponentDrainMode::Graceful,
        };
        let transfer_val = serde_json::to_value(&transfer).unwrap();
        assert_eq!(transfer_val["source"]["kind"], json!("transfer_grant"));
        assert_eq!(
            serde_json::from_value::<ComponentInstall>(transfer_val).unwrap(),
            transfer
        );

        let uninstall = ComponentUninstall {
            job_id: JobId::new("job_comp_5"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            drain_mode: ComponentDrainMode::Force,
        };
        let uninstall_val = serde_json::to_value(&uninstall).unwrap();
        assert_eq!(uninstall_val["drain_mode"], json!("force"));
        assert_eq!(
            serde_json::from_value::<ComponentUninstall>(uninstall_val).unwrap(),
            uninstall
        );
    }

    #[test]
    fn component_progress_and_finished_all_outcomes_roundtrip() {
        let progress = ComponentProgress {
            job_id: JobId::new("job_comp_2"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            stage: ComponentProgressStage::Downloading,
            downloaded_bytes: 12_582_912,
            total_bytes: Some(50_331_648),
            message: Some("downloading archive".to_owned()),
        };
        let progress_val = serde_json::to_value(&progress).unwrap();
        assert_eq!(progress_val["stage"], json!("downloading"));
        assert_eq!(
            serde_json::from_value::<ComponentProgress>(progress_val).unwrap(),
            progress
        );

        let installed = ComponentFinished {
            job_id: JobId::new("job_comp_2"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            outcome: ComponentOutcome::Installed {
                component: Some(InstalledComponentSnapshot {
                    component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
                    version: "0.9.1".to_owned(),
                    variant: Some("cuda-12".to_owned()),
                    active: true,
                    disk_bytes: Some(98_000_000),
                }),
                engine: Some(InstalledEngineRuntimeSnapshot {
                    engine_id: WorkerEngineId::new(ENGINE_ID_AUDIO_CPP),
                    version: "0.9.1".to_owned(),
                    variant: "cuda-12".to_owned(),
                    abi_version: Some("1.0".to_owned()),
                    source_sha256: Some("deadbeef".repeat(8)),
                    supported_backends: vec![AcceleratorBackend::Cuda, AcceleratorBackend::Cpu],
                    disk_bytes: Some(98_000_000),
                }),
            },
        };
        let installed_val = serde_json::to_value(&installed).unwrap();
        assert_eq!(installed_val["outcome"]["status"], json!("installed"));
        assert_eq!(
            serde_json::from_value::<ComponentFinished>(installed_val).unwrap(),
            installed
        );

        let uninstalled = ComponentFinished {
            job_id: JobId::new("job_comp_5"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            outcome: ComponentOutcome::Uninstalled,
        };
        let uninstalled_val = serde_json::to_value(&uninstalled).unwrap();
        assert_eq!(uninstalled_val["outcome"]["status"], json!("uninstalled"));
        assert_eq!(
            serde_json::from_value::<ComponentFinished>(uninstalled_val).unwrap(),
            uninstalled
        );

        let failed = ComponentFinished {
            job_id: JobId::new("job_comp_6"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            outcome: ComponentOutcome::Failed {
                error: TaskError::new(
                    TaskErrorCode::TransferFailed,
                    "checksum mismatch after download",
                ),
            },
        };
        let failed_val = serde_json::to_value(&failed).unwrap();
        assert_eq!(failed_val["outcome"]["status"], json!("failed"));
        assert_eq!(
            serde_json::from_value::<ComponentFinished>(failed_val).unwrap(),
            failed
        );

        let cancelled = ComponentFinished {
            job_id: JobId::new("job_comp_7"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            outcome: ComponentOutcome::Cancelled,
        };
        let cancelled_val = serde_json::to_value(&cancelled).unwrap();
        assert_eq!(cancelled_val["outcome"]["status"], json!("cancelled"));
        assert_eq!(
            serde_json::from_value::<ComponentFinished>(cancelled_val).unwrap(),
            cancelled
        );
    }

    #[test]
    fn component_messages_ignore_unknown_fields_and_apply_defaults() {
        let install: ComponentInstall = serde_json::from_value(json!({
            "job_id": "job_future",
            "component_id": "engine-audio",
            "version": "1.0.0",
            "future_rollout_ring": "canary",
            "source": {
                "kind": "official_signed_manifest",
                "manifest_url": "https://updates.example.com/manifest.json",
                "signature_url": "https://updates.example.com/manifest.json.minisig",
                "future_channel": "stable"
            }
        }))
        .unwrap();
        assert_eq!(install.drain_mode, ComponentDrainMode::Graceful);
        match install.source {
            ComponentInstallSource::OfficialSignedManifest { mirror_urls, .. } => {
                assert!(mirror_urls.is_empty());
            }
            other => panic!("expected OfficialSignedManifest, got {other:?}"),
        }

        let uninstall: ComponentUninstall = serde_json::from_value(json!({
            "job_id": "job_future_u",
            "component_id": "engine-audio",
            "future_purge_cache": true
        }))
        .unwrap();
        assert_eq!(uninstall.drain_mode, ComponentDrainMode::Graceful);

        let progress: ComponentProgress = serde_json::from_value(json!({
            "job_id": "job_future",
            "component_id": "engine-audio",
            "stage": "future_stage_name",
            "future_pct": 50
        }))
        .unwrap();
        assert_eq!(progress.stage, ComponentProgressStage::Unknown);
        assert_eq!(progress.downloaded_bytes, 0);
    }

    #[test]
    fn component_install_debug_redacts_accelerator_credential_and_transfer_grant() {
        let upstream_install = ComponentInstall {
            job_id: JobId::new("job_redact_1"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            version: "0.9.1".to_owned(),
            variant: Some("cuda-12".to_owned()),
            source: ComponentInstallSource::UpstreamRelease {
                download_urls: vec!["https://updates.example.com/audio.tar.gz".to_owned()],
                expected_sha256: "abcdef01".repeat(8),
                companion: None,
                expected_abi_major: Some(1),
                accelerator_credential: Some(RedactedSecret::new(
                    "STRAVIA2.super_secret_accel_token.sig_bytes",
                )),
            },
            drain_mode: ComponentDrainMode::Graceful,
        };

        let upstream_debug = format!("{upstream_install:?}");
        assert!(
            !upstream_debug.contains("super_secret_accel_token"),
            "accelerator_credential leaked in ComponentInstall Debug: {upstream_debug}"
        );
        assert!(
            upstream_debug.contains(REDACTED_PLACEHOLDER),
            "expected redacted placeholder in ComponentInstall Debug: {upstream_debug}"
        );

        let grant_install = ComponentInstall {
            job_id: JobId::new("job_redact_2"),
            component_id: ComponentId::new("runtime-core-addon"),
            version: "1.0.0".to_owned(),
            variant: None,
            source: ComponentInstallSource::TransferGrant {
                grant: Box::new(TransferGrant {
                    url: "https://storage.example.com/pkg.tar.gz?X-Amz-Signature=grant_sig_987"
                        .to_owned(),
                    method: TransferMethod::Get,
                    auth_mode: TransferAuthMode::PresignedUrl,
                    expires_in_ms: 900_000,
                    expires_at_unix_ms: None,
                    expected_sha256: None,
                    max_bytes: None,
                    allowed_mime_prefixes: Vec::new(),
                }),
            },
            drain_mode: ComponentDrainMode::Graceful,
        };

        let grant_debug = format!("{grant_install:?}");
        assert!(
            !grant_debug.contains("grant_sig_987"),
            "presigned query leaked in ComponentInstall Debug: {grant_debug}"
        );
        assert!(
            grant_debug.contains(REDACTED_PLACEHOLDER),
            "expected redacted placeholder in ComponentInstall Debug: {grant_debug}"
        );
    }

    #[test]
    fn component_install_source_debug_redacts_all_url_credentials_and_queries() {
        let official_install = ComponentInstall {
            job_id: JobId::new("job_redact_official"),
            component_id: ComponentId::new("runtime-core-addon"),
            version: "1.0.0".to_owned(),
            variant: None,
            source: ComponentInstallSource::OfficialSignedManifest {
                manifest_url:
                    "https://u1:p1_secret@updates.example.com/m.json?sig=s1&token=t1_secret"
                        .to_owned(),
                signature_url:
                    "https://u2:p2_secret@updates.example.com/m.minisig?sig=s2&token=t2_secret"
                        .to_owned(),
                mirror_urls: vec![
                    "https://u3:p3_secret@mirror.example.com/m.json?sig=s3&token=t3_secret"
                        .to_owned(),
                ],
            },
            drain_mode: ComponentDrainMode::Graceful,
        };
        let official_dbg = format!("{official_install:?}");
        for secret in [
            "p1_secret",
            "t1_secret",
            "p2_secret",
            "t2_secret",
            "p3_secret",
            "t3_secret",
            "u1:",
            "u2:",
            "u3:",
            "sig=s1",
            "sig=s2",
            "sig=s3",
        ] {
            assert!(
                !official_dbg.contains(secret),
                "OfficialSignedManifest Debug leaked {secret}: {official_dbg}"
            );
        }

        let upstream_urls_install = ComponentInstall {
            job_id: JobId::new("job_redact_upstream_urls"),
            component_id: ComponentId::new(COMPONENT_ID_ENGINE_AUDIO),
            version: "0.9.1".to_owned(),
            variant: None,
            source: ComponentInstallSource::UpstreamRelease {
                download_urls: vec![
                    "https://u4:p4_secret@releases.example.com/pkg.tar.gz?sig=s4&token=t4_secret"
                        .to_owned(),
                ],
                expected_sha256: "ab".repeat(32),
                companion: Some(UpstreamCompanionArchive {
                    download_urls: vec![
                        "https://u5:p5_secret@updates.example.com/specs.json?sig=s5&token=t5_secret"
                            .to_owned(),
                    ],
                    expected_sha256: "cd".repeat(32),
                }),
                expected_abi_major: None,
                accelerator_credential: None,
            },
            drain_mode: ComponentDrainMode::Graceful,
        };
        let upstream_dbg = format!("{upstream_urls_install:?}");
        for secret in [
            "u4:",
            "p4_secret",
            "sig=s4",
            "t4_secret",
            "u5:",
            "p5_secret",
            "sig=s5",
            "t5_secret",
        ] {
            assert!(
                !upstream_dbg.contains(secret),
                "UpstreamRelease Debug leaked {secret}: {upstream_dbg}"
            );
        }
        assert!(upstream_dbg.contains(REDACTED_PLACEHOLDER));

        let companion = UpstreamCompanionArchive {
            download_urls: vec![
                "https://u6:p6_secret@updates.example.com/c.json?sig=s6&token=t6_secret".to_owned(),
            ],
            expected_sha256: "ef".repeat(32),
        };
        let companion_dbg = format!("{companion:?}");
        for secret in ["u6:", "p6_secret", "sig=s6", "t6_secret"] {
            assert!(
                !companion_dbg.contains(secret),
                "UpstreamCompanionArchive Debug leaked {secret}: {companion_dbg}"
            );
        }
        assert!(companion_dbg.contains(REDACTED_PLACEHOLDER));

        // Half-populated companion without expected_sha256 is rejected on deserialization.
        assert!(
            serde_json::from_value::<ComponentInstallSource>(json!({
                "kind": "upstream_release",
                "download_urls": ["https://releases.example.com/a.tar.gz"],
                "expected_sha256": "ab".repeat(32),
                "companion": {
                    "download_urls": ["https://updates.example.com/specs.json"]
                }
            }))
            .is_err()
        );

        let upstream_val = serde_json::to_value(&upstream_urls_install).unwrap();
        assert_eq!(
            serde_json::from_value::<ComponentInstall>(upstream_val).unwrap(),
            upstream_urls_install
        );
    }
}
