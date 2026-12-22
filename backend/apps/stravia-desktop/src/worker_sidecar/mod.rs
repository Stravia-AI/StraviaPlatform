pub(crate) mod commands;
pub(crate) mod distribution;
pub(crate) mod process_tree;
pub(crate) mod storage;
pub(crate) mod supervisor;

use std::{
    fmt, fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use anyhow::Context;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use stravia_core::error::ResourceBlocker;
use tauri::Manager;

pub(crate) const DESKTOP_WORKER_STATE_CHANGED_EVENT: &str = "desktop-worker-state-changed";
pub(crate) const WORKER_STATE_DIR_NAME: &str = "worker-state";
pub(crate) const WORKER_LOGS_DIR_NAME: &str = "logs";
pub(crate) const WORKER_LOG_FILENAME: &str = "worker.log";
pub(crate) const WORKER_BIN_DIR_NAME: &str = "worker-bin";
pub(crate) const WORKER_COMPONENTS_DIR_NAME: &str = "components";
pub(crate) const ENGINE_AUDIO_DIR_NAME: &str = "engine-audio";
pub(crate) const IRIS_BUNDLE_DIR_NAME: &str = "iris-bundle";
pub(crate) const WORKER_MODELS_DIR_NAME: &str = "models";
pub(crate) const ACTIVE_POINTER_FILENAME: &str = "active.json";
pub(crate) const STAGING_DIR_PREFIX: &str = ".staging-";

pub(crate) const SIDECAR_EXIT_OK: i32 = 0;
pub(crate) const SIDECAR_EXIT_RECOVERABLE: i32 = 1;
pub(crate) const SIDECAR_EXIT_CONFIG_OR_PERMISSION: i32 = 2;
pub(crate) const SIDECAR_EXIT_PROTOCOL_INCOMPATIBLE: i32 = 10;
pub(crate) const SIDECAR_EXIT_CREDENTIAL_REVOKED: i32 = 11;

pub(crate) const DEFAULT_BACKOFF_SCHEDULE: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
];
pub(crate) const DEFAULT_MAX_CONSECUTIVE_CRASHES: u32 = 5;
pub(crate) const DEFAULT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopWorkerProcessState {
    #[default]
    Stopped,
    Starting,
    Running,
    Draining,
    UpgradeRequired,
    CrashedBackoffStopped,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskUsageBreakdown {
    pub worker_core: u64,
    pub engine_audio: u64,
    #[serde(default)]
    pub engine_llama: u64,
    pub iris_bundle: u64,
    pub models: u64,
    pub worker_state: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopWorkerOperationProgress {
    pub kind: String,
    pub stage: String,
    pub completed_bytes: u64,
    pub total_bytes: Option<u64>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopWorkerState {
    pub enabled: bool,
    pub process_state: DesktopWorkerProcessState,
    pub worker_id: Option<String>,
    pub installed_core_version: Option<String>,
    pub runtime_root: String,
    pub disk_usage_breakdown: DiskUsageBreakdown,
    pub last_exit_error: Option<String>,
    pub log_path: String,
    pub consecutive_crash_count: u32,
    pub operation_progress: Option<DesktopWorkerOperationProgress>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopWorkerError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blockers: Vec<ResourceBlocker>,
}

impl fmt::Display for DesktopWorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for DesktopWorkerError {}

impl DesktopWorkerError {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            blockers: Vec::new(),
        }
    }

    pub(crate) fn main_webview_only() -> Self {
        Self::new(
            "MAIN_WEBVIEW_ONLY",
            "Desktop worker controls are available only to the main WebView.",
        )
    }

    pub(crate) fn worker_core_missing(runtime_root: &Path) -> Self {
        Self::new(
            "WORKER_CORE_MISSING",
            format!(
                "StraviaWorker core binary is not installed under {}.",
                runtime_root.display()
            ),
        )
    }

    pub(crate) fn invalid_active_pointer(detail: impl Into<String>) -> Self {
        Self::new("INVALID_ACTIVE_POINTER", detail)
    }

    pub(crate) fn preference_save_failed(detail: impl Into<String>) -> Self {
        Self::new("PREFERENCE_SAVE_FAILED", detail)
    }

    pub(crate) fn sidecar_spawn_failed(detail: impl Into<String>) -> Self {
        Self::new("SIDECAR_SPAWN_FAILED", detail)
    }

    pub(crate) fn supervisor_unavailable() -> Self {
        Self::new(
            "SUPERVISOR_UNAVAILABLE",
            "Desktop worker supervisor is not running.",
        )
    }

    pub(crate) fn logs_unavailable(detail: impl Into<String>) -> Self {
        Self::new("LOGS_UNAVAILABLE", detail)
    }

    pub(crate) fn path_picker_failed(detail: impl Into<String>) -> Self {
        Self::new("PATH_PICKER_FAILED", detail)
    }

    pub(crate) fn signature_verification_failed(detail: impl Into<String>) -> Self {
        Self::new("SIGNATURE_VERIFICATION_FAILED", detail)
    }

    pub(crate) fn offline_signature_required(detail: impl Into<String>) -> Self {
        Self::new("OFFLINE_SIGNATURE_REQUIRED", detail)
    }

    pub(crate) fn sha256_mismatch(detail: impl Into<String>) -> Self {
        Self::new("SHA256_MISMATCH", detail)
    }

    pub(crate) fn archive_path_traversal(detail: impl Into<String>) -> Self {
        Self::new("ARCHIVE_PATH_TRAVERSAL", detail)
    }

    pub(crate) fn invalid_archive(detail: impl Into<String>) -> Self {
        Self::new("INVALID_ARCHIVE", detail)
    }

    pub(crate) fn update_check_failed(detail: impl Into<String>) -> Self {
        Self::new("UPDATE_CHECK_FAILED", detail)
    }

    pub(crate) fn download_failed(detail: impl Into<String>) -> Self {
        Self::new("DOWNLOAD_FAILED", detail)
    }

    pub(crate) fn core_health_check_failed(detail: impl Into<String>) -> Self {
        Self::new("CORE_HEALTH_CHECK_FAILED", detail)
    }

    pub(crate) fn invalid_migration_target(detail: impl Into<String>) -> Self {
        Self::new("INVALID_MIGRATION_TARGET", detail)
    }

    pub(crate) fn migration_in_progress() -> Self {
        Self::new(
            "MIGRATION_IN_PROGRESS",
            "A runtime root migration or storage operation is already in progress.",
        )
    }

    pub(crate) fn insufficient_disk_space(required_bytes: u64, available_bytes: u64) -> Self {
        Self::new(
            "INSUFFICIENT_DISK_SPACE",
            format!(
                "Target filesystem does not have enough free space: requires {required_bytes} bytes, but only {available_bytes} bytes available."
            ),
        )
    }

    pub(crate) fn migration_failed(detail: impl Into<String>) -> Self {
        Self::new("MIGRATION_FAILED", detail)
    }

    pub(crate) fn worker_must_be_stopped(detail: impl Into<String>) -> Self {
        Self::new("WORKER_MUST_BE_STOPPED", detail)
    }

    pub(crate) fn invalid_purge_scope(detail: impl Into<String>) -> Self {
        Self::new("INVALID_PURGE_SCOPE", detail)
    }

    pub(crate) fn resource_in_use(
        message: impl Into<String>,
        blockers: Vec<ResourceBlocker>,
    ) -> Self {
        Self {
            code: "RESOURCE_IN_USE".to_string(),
            message: message.into(),
            blockers,
        }
    }

    pub(crate) fn purge_failed(detail: impl Into<String>) -> Self {
        Self::new("PURGE_FAILED", detail)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveBinaryPointer {
    pub version: String,
    pub binary_rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default)]
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedActiveBinary {
    pub version: String,
    pub version_dir: PathBuf,
    pub binary_path: PathBuf,
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkerLayout {
    runtime_root: PathBuf,
    state_dir: PathBuf,
}

impl WorkerLayout {
    pub(crate) fn new(runtime_root: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            runtime_root,
            state_dir,
        }
    }

    pub(crate) fn default_runtime_root(app: &tauri::AppHandle, data_dir: &Path) -> PathBuf {
        let local_data = app.path().app_local_data_dir();
        app.state::<crate::DesktopHostConfig>()
            .worker_root(local_data.as_deref().unwrap_or(data_dir))
    }

    pub(crate) fn state_dir_for_data_dir(data_dir: &Path) -> PathBuf {
        data_dir.join(WORKER_STATE_DIR_NAME)
    }

    pub(crate) fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    pub(crate) fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub(crate) fn worker_bin_dir(&self) -> PathBuf {
        self.runtime_root.join(WORKER_BIN_DIR_NAME)
    }

    pub(crate) fn components_dir(&self) -> PathBuf {
        self.runtime_root.join(WORKER_COMPONENTS_DIR_NAME)
    }

    pub(crate) fn components_active_pointer_path(&self) -> PathBuf {
        self.components_dir().join(ACTIVE_POINTER_FILENAME)
    }

    pub(crate) fn component_version_dir(
        &self,
        component_name: &str,
        version_dir_name: &str,
    ) -> Result<PathBuf, DesktopWorkerError> {
        validate_single_segment(component_name, "component_name")?;
        validate_single_segment(version_dir_name, "version_dir_name")?;
        Ok(self
            .components_dir()
            .join(component_name)
            .join(version_dir_name))
    }

    pub(crate) fn active_pointer_path(&self) -> PathBuf {
        self.worker_bin_dir().join(ACTIVE_POINTER_FILENAME)
    }

    pub(crate) fn engine_audio_dir(&self) -> PathBuf {
        self.components_dir().join(ENGINE_AUDIO_DIR_NAME)
    }

    pub(crate) fn engine_llama_dir(&self) -> PathBuf {
        self.components_dir()
            .join(stravia_worker_contract::COMPONENT_ID_ENGINE_LLAMA)
    }

    pub(crate) fn iris_bundle_dir(&self) -> PathBuf {
        self.components_dir().join(IRIS_BUNDLE_DIR_NAME)
    }

    pub(crate) fn models_dir(&self) -> PathBuf {
        self.runtime_root.join(WORKER_MODELS_DIR_NAME)
    }

    pub(crate) fn logs_dir(&self) -> PathBuf {
        self.state_dir.join(WORKER_LOGS_DIR_NAME)
    }

    pub(crate) fn log_file_path(&self) -> PathBuf {
        self.logs_dir().join(WORKER_LOG_FILENAME)
    }

    pub(crate) fn ensure_state_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(self.logs_dir())
    }

    pub(crate) fn version_dir(&self, version: &str) -> Result<PathBuf, DesktopWorkerError> {
        validate_single_segment(version, "version")?;
        Ok(self.worker_bin_dir().join(version))
    }

    pub(crate) fn read_active_pointer(
        &self,
    ) -> Result<Option<ActiveBinaryPointer>, DesktopWorkerError> {
        let path = self.active_pointer_path();
        match fs::read(&path) {
            Ok(bytes) => {
                let pointer: ActiveBinaryPointer =
                    serde_json::from_slice(&bytes).map_err(|err| {
                        DesktopWorkerError::invalid_active_pointer(format!(
                            "Failed to parse {}: {err}",
                            path.display()
                        ))
                    })?;
                validate_active_pointer(&pointer)?;
                Ok(Some(pointer))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(DesktopWorkerError::invalid_active_pointer(format!(
                "Failed to read {}: {err}",
                path.display()
            ))),
        }
    }

    pub(crate) fn read_active_binary(
        &self,
    ) -> Result<Option<ResolvedActiveBinary>, DesktopWorkerError> {
        let Some(pointer) = self.read_active_pointer()? else {
            return Ok(None);
        };
        let version_dir = self.version_dir(&pointer.version)?;
        let binary_path = version_dir.join(&pointer.binary_rel_path);
        if !binary_path.is_file() {
            return Err(DesktopWorkerError::worker_core_missing(&self.runtime_root));
        }
        Ok(Some(ResolvedActiveBinary {
            version: pointer.version,
            version_dir,
            binary_path,
            sha256: pointer.sha256,
        }))
    }

    /// Atomically writes `<runtime-root>/worker-bin/active.json` using temp file + fsync + rename.
    pub(crate) fn write_active_pointer(&self, pointer: &ActiveBinaryPointer) -> anyhow::Result<()> {
        validate_active_pointer(pointer).map_err(|err| anyhow::anyhow!("{err}"))?;
        let bin_dir = self.worker_bin_dir();
        fs::create_dir_all(&bin_dir)
            .with_context(|| format!("failed to create {}", bin_dir.display()))?;
        let target = self.active_pointer_path();
        let payload = serde_json::to_vec_pretty(pointer)?;

        let mut temp = tempfile::NamedTempFile::new_in(&bin_dir)
            .with_context(|| format!("failed to create temp file in {}", bin_dir.display()))?;
        temp.write_all(&payload)?;
        temp.as_file().sync_all()?;
        temp.persist(&target)
            .map_err(|err| err.error)
            .with_context(|| format!("failed to persist {}", target.display()))?;
        Ok(())
    }
}

pub(crate) fn validate_single_segment(value: &str, field: &str) -> Result<(), DesktopWorkerError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed != value {
        return Err(DesktopWorkerError::invalid_active_pointer(format!(
            "active.json field `{field}` must be non-empty without surrounding whitespace"
        )));
    }
    let mut components = Path::new(value).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(DesktopWorkerError::invalid_active_pointer(format!(
            "active.json field `{field}` must be a single relative path segment"
        ))),
    }
}

pub(crate) fn validate_relative_subpath(
    value: &str,
    field: &str,
) -> Result<(), DesktopWorkerError> {
    if value.trim().is_empty() {
        return Err(DesktopWorkerError::invalid_active_pointer(format!(
            "active.json field `{field}` must not be empty"
        )));
    }
    let mut has_normal = false;
    for component in Path::new(value).components() {
        match component {
            Component::Normal(_) => has_normal = true,
            _ => {
                return Err(DesktopWorkerError::invalid_active_pointer(format!(
                    "active.json field `{field}` must not contain absolute or parent path segments"
                )));
            }
        }
    }
    if !has_normal {
        return Err(DesktopWorkerError::invalid_active_pointer(format!(
            "active.json field `{field}` must reference a file"
        )));
    }
    Ok(())
}

fn validate_active_pointer(pointer: &ActiveBinaryPointer) -> Result<(), DesktopWorkerError> {
    validate_single_segment(&pointer.version, "version")?;
    validate_relative_subpath(&pointer.binary_rel_path, "binary_rel_path")?;
    Ok(())
}

/// Extension seam for resolving or lazily downloading the `stravia-worker` core binary.
///
/// Ticket 02 supplies [`LocalActiveCoreProvider`], which resolves `<runtime-root>/worker-bin/active.json`
/// and returns a structured `WORKER_CORE_MISSING` error when absent. Ticket 03 plugs in lazy
/// download + Minisign verification behind this trait without altering the supervisor loop.
#[async_trait]
pub(crate) trait WorkerCoreProvider: Send + Sync {
    async fn ensure_core_binary(
        &self,
        layout: &WorkerLayout,
    ) -> Result<ResolvedActiveBinary, DesktopWorkerError>;
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Default)]
pub(crate) struct LocalActiveCoreProvider;

#[async_trait]
impl WorkerCoreProvider for LocalActiveCoreProvider {
    async fn ensure_core_binary(
        &self,
        layout: &WorkerLayout,
    ) -> Result<ResolvedActiveBinary, DesktopWorkerError> {
        layout
            .read_active_binary()?
            .ok_or_else(|| DesktopWorkerError::worker_core_missing(layout.runtime_root()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_pointer_atomic_roundtrip_and_missing_core_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir);

        assert!(
            layout
                .read_active_binary()
                .expect("no error when absent")
                .is_none()
        );

        let version_dir = layout.version_dir("0.1.0").expect("valid version");
        fs::create_dir_all(&version_dir).expect("create version dir");
        let binary_path = version_dir.join("stravia-worker");
        fs::write(&binary_path, b"#!/bin/sh\n").expect("write dummy binary");

        let pointer = ActiveBinaryPointer {
            version: "0.1.0".to_string(),
            binary_rel_path: "stravia-worker".to_string(),
            sha256: Some("abc123".to_string()),
            updated_at_ms: 1_700_000_000_000,
        };
        layout
            .write_active_pointer(&pointer)
            .expect("write active.json");

        let resolved = layout
            .read_active_binary()
            .expect("read active binary")
            .expect("active binary present");
        assert_eq!(resolved.version, "0.1.0");
        assert_eq!(resolved.binary_path, binary_path);
        assert_eq!(resolved.sha256.as_deref(), Some("abc123"));

        // Removing the binary causes structured WORKER_CORE_MISSING error.
        fs::remove_file(&binary_path).expect("remove binary");
        let err = layout
            .read_active_binary()
            .expect_err("missing binary should error");
        assert_eq!(err.code, "WORKER_CORE_MISSING");
    }

    #[test]
    fn active_pointer_rejects_path_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = WorkerLayout::new(
            dir.path().join("worker-runtime"),
            dir.path().join("worker-state"),
        );

        let bad_version = ActiveBinaryPointer {
            version: "../escape".to_string(),
            binary_rel_path: "stravia-worker".to_string(),
            sha256: None,
            updated_at_ms: 0,
        };
        assert!(layout.write_active_pointer(&bad_version).is_err());

        let bad_rel = ActiveBinaryPointer {
            version: "0.1.0".to_string(),
            binary_rel_path: "../../etc/passwd".to_string(),
            sha256: None,
            updated_at_ms: 0,
        };
        assert!(layout.write_active_pointer(&bad_rel).is_err());
    }
}
