use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use flate2::read::GzDecoder;
use parking_lot::RwLock;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stravia_admin::updates::UpdateChannel;
use stravia_core::outbound_proxy::ResolvedOutboundProxy;
use tar::Archive as TarArchive;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;
use zip::ZipArchive;

use super::{
    ActiveBinaryPointer, DesktopWorkerError, DesktopWorkerOperationProgress, DesktopWorkerState,
    ResolvedActiveBinary, STAGING_DIR_PREFIX, WorkerCoreProvider, WorkerLayout,
    supervisor::{SidecarHostBridge, StateEventSink},
    validate_relative_subpath, validate_single_segment,
};

pub(crate) const DEFAULT_UPDATER_BASE_URL: &str = "https://updater.stravia.cn";

/// Independent official Worker Runtime Minisign public key embedded in `stravia-desktop`.
///
/// Trust-root separation invariant:
/// - Distinct from the Desktop application updater key (`ADR-0039`, `tauri.conf.json`).
/// - Distinct from the plugin catalog distribution key (`ADR-0091`, `stravia-core`).
/// - Used exclusively to authenticate `stravia-worker` core releases and EE `iris-bundle` packages.
pub(crate) const OFFICIAL_WORKER_RUNTIME_MINISIGN_PUBLIC_KEY: &str =
    "RWR7jp4AmbaAFwWp2lgZ0L9yQK2l26ffRmY2gDJv7i2SaSN26ql0CZWt";

const MAX_MANIFEST_BYTES: usize = 512 * 1024;
const MAX_SIGNATURE_BYTES: usize = 4 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 65_536;
const MAX_EXTRACTED_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB upper bound (covers EE iris-bundle)

pub(crate) const DEFAULT_HELLO_ACK_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const DEFAULT_CORE_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const DEFAULT_UPGRADE_MAX_START_ATTEMPTS: u32 = 2;
pub(crate) const DEFAULT_UPGRADE_RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone, Debug)]
pub(crate) struct WorkerDistributionConfig {
    pub updater_base_url: String,
    pub minisign_public_key: String,
    pub target_platform: String,
    pub hello_ack_timeout: Duration,
    pub drain_timeout: Duration,
    pub upgrade_max_start_attempts: u32,
    pub upgrade_retry_delay: Duration,
}

impl Default for WorkerDistributionConfig {
    fn default() -> Self {
        Self::from_updater_url(None)
    }
}

impl WorkerDistributionConfig {
    pub(crate) fn from_updater_url(updater_url: Option<&str>) -> Self {
        let updater_base_url = updater_url
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_UPDATER_BASE_URL.to_string());
        Self {
            updater_base_url,
            minisign_public_key: OFFICIAL_WORKER_RUNTIME_MINISIGN_PUBLIC_KEY.to_string(),
            target_platform: current_target_platform().to_string(),
            hello_ack_timeout: DEFAULT_HELLO_ACK_TIMEOUT,
            drain_timeout: DEFAULT_CORE_DRAIN_TIMEOUT,
            upgrade_max_start_attempts: DEFAULT_UPGRADE_MAX_START_ATTEMPTS,
            upgrade_retry_delay: DEFAULT_UPGRADE_RETRY_DELAY,
        }
    }
}

pub(crate) fn current_target_platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("macos", "aarch64") => "darwin-aarch64",
        ("macos", "x86_64") => "darwin-x86_64",
        ("windows", "x86_64") => "windows-x86_64",
        ("windows", "aarch64") => "windows-aarch64",
        _ => "unknown-unknown",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreUpdateDrainMode {
    #[default]
    Graceful,
    Force,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerCoreReleaseManifest {
    pub schema_version: u32,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_major: Option<u32>,
    pub platforms: BTreeMap<String, WorkerCorePlatformArtifact>,
}

fn default_artifact_format() -> String {
    if cfg!(windows) {
        "zip".to_string()
    } else {
        "tar.gz".to_string()
    }
}

fn default_binary_rel_path() -> String {
    if cfg!(windows) {
        "stravia-worker.exe".to_string()
    } else {
        "stravia-worker".to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerCorePlatformArtifact {
    pub url: String,
    pub signature_url: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default = "default_artifact_format")]
    pub format: String,
    #[serde(default = "default_binary_rel_path")]
    pub binary_rel_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopWorkerCoreUpdateCheck {
    pub channel: String,
    pub platform: String,
    pub current_version: Option<String>,
    pub latest_version: String,
    pub update_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_major: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_size: Option<u64>,
    pub artifact_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopWorkerCoreInstallResult {
    pub state: DesktopWorkerState,
    pub installed_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    pub rolled_back: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_reason: Option<String>,
    pub old_version_cleaned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfflinePackageKind {
    WorkerCore,
    IrisBundle,
    EngineAudio,
    EngineLlama,
}

#[derive(Clone, Debug, Deserialize)]
pub struct OfflinePackageImportRequest {
    pub package_kind: OfflinePackageKind,
    pub archive_path: String,
    #[serde(default)]
    pub signature_path: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub drain_mode: CoreUpdateDrainMode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentProvenance {
    pub source: String,
    pub trusted_by_stravia_minisign: bool,
    pub archive_sha256: String,
    pub imported_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentActiveEntry {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    pub dir_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ComponentProvenance>,
    // Worker 写入的 ABI、构建摘要、设备等字段不能因另一个组件离线导入而丢失。
    #[serde(flatten)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentsActiveManifest {
    #[serde(default)]
    pub components: BTreeMap<String, ComponentActiveEntry>,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(flatten)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflinePackageImportResult {
    pub package_kind: OfflinePackageKind,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    pub install_dir: String,
    pub provenance: ComponentProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_install: Option<DesktopWorkerCoreInstallResult>,
}

#[derive(Clone, Debug)]
pub(crate) struct StagedCoreRelease {
    pub pointer: ActiveBinaryPointer,
    pub version_dir: PathBuf,
    pub binary_path: PathBuf,
    pub replaced_backup_dir: Option<PathBuf>,
}

impl StagedCoreRelease {
    pub(crate) fn cleanup_backup(&self) {
        if let Some(backup_dir) = self.replaced_backup_dir.as_ref()
            && backup_dir.exists()
            && let Err(error) = fs::remove_dir_all(backup_dir)
        {
            tracing::warn!(
                path = %backup_dir.display(),
                %error,
                "failed to clean up previous version backup directory after core activation"
            );
        }
    }

    pub(crate) fn restore_backup(&self) {
        let Some(backup_dir) = self.replaced_backup_dir.as_ref() else {
            return;
        };
        if !backup_dir.exists() {
            return;
        }
        if self.version_dir.exists()
            && let Err(error) = fs::remove_dir_all(&self.version_dir)
        {
            tracing::warn!(
                path = %self.version_dir.display(),
                %error,
                "failed to remove failed version directory before restoring backup"
            );
        }
        if let Err(error) = fs::rename(backup_dir, &self.version_dir) {
            tracing::warn!(
                backup = %backup_dir.display(),
                target = %self.version_dir.display(),
                %error,
                "failed to restore previous version backup directory during rollback"
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArchiveFormat {
    TarGz,
    Zip,
    Raw,
}

impl ArchiveFormat {
    pub(crate) fn from_format_str(value: &str) -> Result<Self, DesktopWorkerError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "tar.gz" | "tgz" => Ok(Self::TarGz),
            "zip" => Ok(Self::Zip),
            "raw" | "bin" => Ok(Self::Raw),
            other => Err(DesktopWorkerError::invalid_archive(format!(
                "Unsupported archive format `{other}`."
            ))),
        }
    }

    pub(crate) fn detect_from_path(path: &Path) -> Result<Self, DesktopWorkerError> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            Ok(Self::TarGz)
        } else if name.ends_with(".zip") {
            Ok(Self::Zip)
        } else {
            Err(DesktopWorkerError::invalid_archive(format!(
                "Unsupported offline archive extension for `{}` (expected .tar.gz, .tgz, or .zip).",
                path.display()
            )))
        }
    }
}

/// RAII staging directory `<runtime-root>/.staging-<uuid>/` that is unconditionally
/// removed on drop so failed downloads, verifications, or extractions never leave residue.
pub(crate) struct StagingDirGuard {
    path: PathBuf,
}

impl StagingDirGuard {
    pub(crate) fn create_in(runtime_root: &Path) -> Result<Self, DesktopWorkerError> {
        fs::create_dir_all(runtime_root).map_err(|err| {
            DesktopWorkerError::download_failed(format!(
                "Failed to prepare runtime root {}: {err}",
                runtime_root.display()
            ))
        })?;
        let path = runtime_root.join(format!("{STAGING_DIR_PREFIX}{}", Uuid::new_v4()));
        fs::create_dir_all(&path).map_err(|err| {
            DesktopWorkerError::download_failed(format!(
                "Failed to create staging directory {}: {err}",
                path.display()
            ))
        })?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if self.path.exists()
            && let Err(error) = fs::remove_dir_all(&self.path)
        {
            tracing::warn!(
                path = %self.path.display(),
                %error,
                "failed to clean up staging directory on drop"
            );
        }
    }
}

pub(crate) fn now_timestamp_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn parse_minisign_public_key(
    public_key: &str,
) -> Result<minisign_verify::PublicKey, DesktopWorkerError> {
    if public_key.len() > MAX_SIGNATURE_BYTES {
        return Err(DesktopWorkerError::signature_verification_failed(
            "Worker Runtime Minisign public key exceeds maximum length.",
        ));
    }
    let mut lines = public_key.lines();
    let first = lines.next().ok_or_else(|| {
        DesktopWorkerError::signature_verification_failed("Missing Worker Runtime Minisign key.")
    })?;
    let encoded = if first.starts_with("untrusted comment:") {
        lines.next().ok_or_else(|| {
            DesktopWorkerError::signature_verification_failed(
                "Missing encoded Worker Runtime Minisign key payload.",
            )
        })?
    } else {
        first
    };
    if lines.next().is_some() {
        return Err(DesktopWorkerError::signature_verification_failed(
            "Unexpected trailing lines in Worker Runtime Minisign public key.",
        ));
    }
    minisign_verify::PublicKey::from_base64(encoded.trim()).map_err(|err| {
        DesktopWorkerError::signature_verification_failed(format!(
            "Invalid Worker Runtime Minisign public key: {err}"
        ))
    })
}

pub(crate) fn verify_minisign_bytes(
    bytes: &[u8],
    signature_text: &str,
    public_key: &str,
) -> Result<(), DesktopWorkerError> {
    if signature_text.len() > MAX_SIGNATURE_BYTES {
        return Err(DesktopWorkerError::signature_verification_failed(
            "Minisign signature exceeds 4 KiB limit.",
        ));
    }
    let key = parse_minisign_public_key(public_key)?;
    let signature = minisign_verify::Signature::decode(signature_text.trim()).map_err(|err| {
        DesktopWorkerError::signature_verification_failed(format!(
            "Invalid Minisign signature format: {err}"
        ))
    })?;
    key.verify(bytes, &signature, false).map_err(|err| {
        DesktopWorkerError::signature_verification_failed(format!(
            "Worker Runtime Minisign signature verification failed: {err}"
        ))
    })
}

pub(crate) fn verify_minisign_file(
    file_path: &Path,
    signature_text: &str,
    public_key: &str,
) -> Result<(), DesktopWorkerError> {
    let bytes = fs::read(file_path).map_err(|err| {
        DesktopWorkerError::signature_verification_failed(format!(
            "Failed to read {} for Minisign verification: {err}",
            file_path.display()
        ))
    })?;
    verify_minisign_bytes(&bytes, signature_text, public_key)
}

pub(crate) fn sha256_hex_file(path: &Path) -> Result<String, DesktopWorkerError> {
    let mut file = File::open(path).map_err(|err| {
        DesktopWorkerError::invalid_archive(format!("Failed to open {}: {err}", path.display()))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf).map_err(|err| {
            DesktopWorkerError::invalid_archive(format!(
                "Failed to read {} while hashing: {err}",
                path.display()
            ))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn validate_sha256_format(digest: &str) -> Result<String, DesktopWorkerError> {
    let normalized = digest.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(DesktopWorkerError::sha256_mismatch(format!(
            "Invalid SHA-256 hex digest `{digest}`."
        )));
    }
    Ok(normalized)
}

fn sanitize_archive_entry_path(raw: &Path) -> Result<PathBuf, DesktopWorkerError> {
    let raw_str = raw.to_string_lossy();
    if raw_str.contains('\0') {
        return Err(DesktopWorkerError::archive_path_traversal(
            "Archive entry path contains NUL byte.",
        ));
    }
    let mut sanitized = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(part) => sanitized.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(DesktopWorkerError::archive_path_traversal(format!(
                    "Archive entry `{}` attempts path traversal outside extraction root.",
                    raw.display()
                )));
            }
        }
    }
    Ok(sanitized)
}

pub(crate) fn safe_extract_archive(
    archive_path: &Path,
    format: ArchiveFormat,
    dest_dir: &Path,
    raw_target_rel_path: Option<&str>,
) -> Result<Vec<PathBuf>, DesktopWorkerError> {
    fs::create_dir_all(dest_dir).map_err(|err| {
        DesktopWorkerError::invalid_archive(format!(
            "Failed to create extraction directory {}: {err}",
            dest_dir.display()
        ))
    })?;

    match format {
        ArchiveFormat::Raw => {
            let rel = raw_target_rel_path.unwrap_or("stravia-worker");
            validate_relative_subpath(rel, "binary_rel_path")?;
            let target = dest_dir.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    DesktopWorkerError::invalid_archive(format!(
                        "Failed to prepare target dir {}: {err}",
                        parent.display()
                    ))
                })?;
            }
            fs::copy(archive_path, &target).map_err(|err| {
                DesktopWorkerError::invalid_archive(format!(
                    "Failed to copy raw binary into staging: {err}"
                ))
            })?;
            Ok(vec![PathBuf::from(rel)])
        }
        ArchiveFormat::TarGz => safe_extract_tar_gz(archive_path, dest_dir),
        ArchiveFormat::Zip => safe_extract_zip(archive_path, dest_dir),
    }
}

fn safe_extract_tar_gz(
    archive_path: &Path,
    dest_dir: &Path,
) -> Result<Vec<PathBuf>, DesktopWorkerError> {
    let file = File::open(archive_path).map_err(|err| {
        DesktopWorkerError::invalid_archive(format!(
            "Failed to open tar.gz archive {}: {err}",
            archive_path.display()
        ))
    })?;
    let decoder = GzDecoder::new(file);
    let mut archive = TarArchive::new(decoder);
    let entries = archive.entries().map_err(|err| {
        DesktopWorkerError::invalid_archive(format!("Invalid tar.gz archive structure: {err}"))
    })?;

    let mut extracted_files = Vec::new();
    let mut entry_count = 0usize;
    let mut total_bytes = 0u64;

    for entry_res in entries {
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(DesktopWorkerError::invalid_archive(
                "Archive exceeds maximum entry count.",
            ));
        }

        let mut entry = entry_res.map_err(|err| {
            DesktopWorkerError::invalid_archive(format!("Corrupt tar.gz entry: {err}"))
        })?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(DesktopWorkerError::archive_path_traversal(
                "Archive symlinks and hardlinks are forbidden for safety.",
            ));
        }

        let raw_path = entry
            .path()
            .map_err(|err| {
                DesktopWorkerError::invalid_archive(format!("Invalid tar entry path: {err}"))
            })?
            .into_owned();
        let rel_path = sanitize_archive_entry_path(&raw_path)?;
        if rel_path.as_os_str().is_empty() {
            continue;
        }

        let out_path = dest_dir.join(&rel_path);
        if entry_type.is_dir() {
            fs::create_dir_all(&out_path).map_err(|err| {
                DesktopWorkerError::invalid_archive(format!(
                    "Failed to create directory {}: {err}",
                    out_path.display()
                ))
            })?;
            continue;
        }
        if !entry_type.is_file() {
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                DesktopWorkerError::invalid_archive(format!(
                    "Failed to create parent directory {}: {err}",
                    parent.display()
                ))
            })?;
        }

        let mut out_file = File::create(&out_path).map_err(|err| {
            DesktopWorkerError::invalid_archive(format!(
                "Failed to extract file {}: {err}",
                out_path.display()
            ))
        })?;
        let written = copy_bounded(&mut entry, &mut out_file, MAX_EXTRACTED_BYTES - total_bytes)?;
        total_bytes = total_bytes.saturating_add(written);
        extracted_files.push(rel_path);
    }

    if extracted_files.is_empty() {
        return Err(DesktopWorkerError::invalid_archive(
            "Archive does not contain any extractable files.",
        ));
    }

    Ok(extracted_files)
}

fn safe_extract_zip(
    archive_path: &Path,
    dest_dir: &Path,
) -> Result<Vec<PathBuf>, DesktopWorkerError> {
    let file = File::open(archive_path).map_err(|err| {
        DesktopWorkerError::invalid_archive(format!(
            "Failed to open zip archive {}: {err}",
            archive_path.display()
        ))
    })?;
    let mut archive = ZipArchive::new(file).map_err(|err| {
        DesktopWorkerError::invalid_archive(format!("Invalid zip archive structure: {err}"))
    })?;

    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(DesktopWorkerError::invalid_archive(
            "Zip archive exceeds maximum entry count.",
        ));
    }

    let mut extracted_files = Vec::new();
    let mut total_bytes = 0u64;

    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).map_err(|err| {
            DesktopWorkerError::invalid_archive(format!("Corrupt zip entry #{idx}: {err}"))
        })?;

        if entry.is_symlink() {
            return Err(DesktopWorkerError::archive_path_traversal(
                "Zip archive symlinks are forbidden for safety.",
            ));
        }

        let raw_name = entry
            .name()
            .map_err(|err| {
                DesktopWorkerError::invalid_archive(format!("Invalid zip entry name #{idx}: {err}"))
            })?
            .into_owned();
        let rel_path = sanitize_archive_entry_path(Path::new(&raw_name))?;
        if rel_path.as_os_str().is_empty() {
            continue;
        }

        let out_path = dest_dir.join(&rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|err| {
                DesktopWorkerError::invalid_archive(format!(
                    "Failed to create directory {}: {err}",
                    out_path.display()
                ))
            })?;
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                DesktopWorkerError::invalid_archive(format!(
                    "Failed to create parent directory {}: {err}",
                    parent.display()
                ))
            })?;
        }

        let mut out_file = File::create(&out_path).map_err(|err| {
            DesktopWorkerError::invalid_archive(format!(
                "Failed to extract file {}: {err}",
                out_path.display()
            ))
        })?;
        let written = copy_bounded(&mut entry, &mut out_file, MAX_EXTRACTED_BYTES - total_bytes)?;
        total_bytes = total_bytes.saturating_add(written);
        extracted_files.push(rel_path);
    }

    if extracted_files.is_empty() {
        return Err(DesktopWorkerError::invalid_archive(
            "Zip archive does not contain any extractable files.",
        ));
    }

    Ok(extracted_files)
}

fn copy_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    remaining_budget: u64,
) -> Result<u64, DesktopWorkerError> {
    let mut buf = [0u8; 64 * 1024];
    let mut copied = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|err| {
            DesktopWorkerError::invalid_archive(format!("Failed reading archive entry: {err}"))
        })?;
        if n == 0 {
            break;
        }
        copied = copied.saturating_add(n as u64);
        if copied > remaining_budget {
            return Err(DesktopWorkerError::invalid_archive(
                "Extracted archive content exceeds maximum allowed size.",
            ));
        }
        writer.write_all(&buf[..n]).map_err(|err| {
            DesktopWorkerError::invalid_archive(format!("Failed writing extracted file: {err}"))
        })?;
    }
    Ok(copied)
}

fn set_executable_permissions(binary_path: &Path) -> Result<(), DesktopWorkerError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(binary_path)
            .map_err(|err| {
                DesktopWorkerError::download_failed(format!(
                    "Failed to inspect binary permissions for {}: {err}",
                    binary_path.display()
                ))
            })?
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(binary_path, perms).map_err(|err| {
            DesktopWorkerError::download_failed(format!(
                "Failed to set executable bit (0755) on {}: {err}",
                binary_path.display()
            ))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = binary_path;
    }
    Ok(())
}

fn promote_directory_atomic(
    source_dir: &Path,
    target_dir: &Path,
) -> Result<Option<PathBuf>, DesktopWorkerError> {
    let parent = target_dir.parent().ok_or_else(|| {
        DesktopWorkerError::download_failed(format!(
            "Target directory {} has no parent.",
            target_dir.display()
        ))
    })?;
    fs::create_dir_all(parent).map_err(|err| {
        DesktopWorkerError::download_failed(format!(
            "Failed to create target parent {}: {err}",
            parent.display()
        ))
    })?;

    let backup_dir = if target_dir.exists() {
        let backup = parent.join(format!(".backup-{}", Uuid::new_v4()));
        fs::rename(target_dir, &backup).map_err(|err| {
            DesktopWorkerError::download_failed(format!(
                "Failed to move existing directory {} aside to {}: {err}",
                target_dir.display(),
                backup.display()
            ))
        })?;
        Some(backup)
    } else {
        None
    };

    if let Err(err) = fs::rename(source_dir, target_dir) {
        if let Some(backup) = backup_dir.as_ref()
            && let Err(restore_err) = fs::rename(backup, target_dir)
        {
            tracing::warn!(
                backup = %backup.display(),
                target = %target_dir.display(),
                error = %restore_err,
                "failed to restore backup directory after promotion error"
            );
        }
        return Err(DesktopWorkerError::download_failed(format!(
            "Failed to promote staged release into {}: {err}",
            target_dir.display()
        )));
    }

    Ok(backup_dir)
}

pub(crate) fn is_newer_version(current: Option<&str>, latest: &str) -> bool {
    let Some(current) = current else {
        return true;
    };
    match (
        Version::parse(current.trim()),
        Version::parse(latest.trim()),
    ) {
        (Ok(cur), Ok(lat)) => lat > cur,
        _ => current.trim() != latest.trim(),
    }
}

pub(crate) fn build_updater_http_client(
    proxy: &ResolvedOutboundProxy,
) -> Result<reqwest::Client, DesktopWorkerError> {
    let builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300));
    let configure = proxy.reqwest_client_config().map_err(|err| {
        DesktopWorkerError::download_failed(format!(
            "Failed to configure updater outbound proxy: {err}"
        ))
    })?;
    configure(builder).build().map_err(|err| {
        DesktopWorkerError::download_failed(format!(
            "Failed to construct updater HTTP client: {err}"
        ))
    })
}

pub(crate) struct ProgressEmitter {
    state: Arc<RwLock<DesktopWorkerState>>,
    event_sink: Arc<dyn StateEventSink>,
}

impl ProgressEmitter {
    pub(crate) fn new(
        state: Arc<RwLock<DesktopWorkerState>>,
        event_sink: Arc<dyn StateEventSink>,
    ) -> Self {
        Self { state, event_sink }
    }

    pub(crate) fn set(&self, progress: Option<DesktopWorkerOperationProgress>) {
        let snapshot = {
            let mut guard = self.state.write();
            guard.operation_progress = progress;
            guard.clone()
        };
        self.event_sink.emit_state_changed(&snapshot);
    }
}

struct ProgressResetGuard<'a> {
    emitter: &'a ProgressEmitter,
}

impl<'a> ProgressResetGuard<'a> {
    fn new(emitter: &'a ProgressEmitter) -> Self {
        Self { emitter }
    }
}

impl Drop for ProgressResetGuard<'_> {
    fn drop(&mut self) {
        self.emitter.set(None);
    }
}

#[derive(Clone)]
pub(crate) struct WorkerDistributionService {
    config: WorkerDistributionConfig,
}

impl WorkerDistributionService {
    pub(crate) fn new(config: WorkerDistributionConfig) -> Self {
        Self { config }
    }

    pub(crate) async fn fetch_signed_manifest(
        &self,
        channel: UpdateChannel,
        proxy: &ResolvedOutboundProxy,
    ) -> Result<WorkerCoreReleaseManifest, DesktopWorkerError> {
        let client = build_updater_http_client(proxy)?;
        let base = self.config.updater_base_url.trim_end_matches('/');
        let channel_str = channel.as_str();
        let manifest_url = format!("{base}/worker-core/{channel_str}/manifest.json");
        let sig_url = format!("{base}/worker-core/{channel_str}/manifest.json.minisig");

        let manifest_bytes = fetch_bounded_bytes(&client, &manifest_url, MAX_MANIFEST_BYTES)
            .await
            .map_err(|err| {
                DesktopWorkerError::update_check_failed(format!(
                    "Failed to fetch worker core manifest from {manifest_url}: {err}"
                ))
            })?;
        let sig_bytes = fetch_bounded_bytes(&client, &sig_url, MAX_SIGNATURE_BYTES)
            .await
            .map_err(|err| {
                DesktopWorkerError::update_check_failed(format!(
                    "Failed to fetch worker core manifest signature from {sig_url}: {err}"
                ))
            })?;
        let sig_text = String::from_utf8(sig_bytes).map_err(|_| {
            DesktopWorkerError::signature_verification_failed(
                "Manifest .minisig signature is not valid UTF-8.",
            )
        })?;

        // Authenticate exact manifest bytes BEFORE interpreting any JSON.
        verify_minisign_bytes(&manifest_bytes, &sig_text, &self.config.minisign_public_key)?;

        let manifest: WorkerCoreReleaseManifest =
            serde_json::from_slice(&manifest_bytes).map_err(|err| {
                DesktopWorkerError::update_check_failed(format!(
                    "Failed to parse verified worker core manifest JSON: {err}"
                ))
            })?;

        if manifest.schema_version != 1 {
            return Err(DesktopWorkerError::update_check_failed(format!(
                "Unsupported worker core manifest schema_version {}.",
                manifest.schema_version
            )));
        }
        validate_single_segment(&manifest.version, "version")?;
        Ok(manifest)
    }

    pub(crate) async fn check_core_update(
        &self,
        layout: &WorkerLayout,
        channel: UpdateChannel,
        proxy: &ResolvedOutboundProxy,
    ) -> Result<DesktopWorkerCoreUpdateCheck, DesktopWorkerError> {
        let manifest = self.fetch_signed_manifest(channel, proxy).await?;
        let artifact = manifest
            .platforms
            .get(&self.config.target_platform)
            .ok_or_else(|| {
                DesktopWorkerError::update_check_failed(format!(
                    "Worker core manifest {} does not publish an artifact for platform `{}`.",
                    manifest.version, self.config.target_platform
                ))
            })?;
        let sha256 = validate_sha256_format(&artifact.sha256)?;
        let current_version = layout
            .read_active_binary()
            .ok()
            .flatten()
            .map(|bin| bin.version);
        let update_available = is_newer_version(current_version.as_deref(), &manifest.version);

        Ok(DesktopWorkerCoreUpdateCheck {
            channel: channel.as_str().to_string(),
            platform: self.config.target_platform.clone(),
            current_version,
            latest_version: manifest.version,
            update_available,
            published_at: manifest.published_at,
            notes: manifest.notes,
            protocol_major: manifest.protocol_major,
            artifact_size: artifact.size,
            artifact_sha256: sha256,
        })
    }

    pub(crate) async fn download_and_stage_core(
        &self,
        layout: &WorkerLayout,
        channel: UpdateChannel,
        proxy: &ResolvedOutboundProxy,
        progress: &ProgressEmitter,
    ) -> Result<StagedCoreRelease, DesktopWorkerError> {
        let _reset = ProgressResetGuard::new(progress);
        progress.set(Some(DesktopWorkerOperationProgress {
            kind: "core_download".to_string(),
            stage: "fetching_manifest".to_string(),
            completed_bytes: 0,
            total_bytes: None,
            message: Some("Checking StraviaWorker core release manifest...".to_string()),
        }));

        let manifest = self.fetch_signed_manifest(channel, proxy).await?;
        let artifact = manifest
            .platforms
            .get(&self.config.target_platform)
            .ok_or_else(|| {
                DesktopWorkerError::download_failed(format!(
                    "Worker core release {} has no artifact for `{}`.",
                    manifest.version, self.config.target_platform
                ))
            })?;
        let expected_sha256 = validate_sha256_format(&artifact.sha256)?;
        let format = ArchiveFormat::from_format_str(&artifact.format)?;
        validate_relative_subpath(&artifact.binary_rel_path, "binary_rel_path")?;

        let client = build_updater_http_client(proxy)?;
        let staging = StagingDirGuard::create_in(layout.runtime_root())?;
        let artifact_path = staging.path().join("artifact");

        // Stream artifact directly via Rust reqwest client to disk (avoids macOS quarantine).
        let mut response = client
            .get(&artifact.url)
            .send()
            .await
            .map_err(|err| {
                DesktopWorkerError::download_failed(format!(
                    "Failed to download worker core artifact {}: {err}",
                    artifact.url
                ))
            })?
            .error_for_status()
            .map_err(|err| {
                DesktopWorkerError::download_failed(format!(
                    "Worker core artifact download returned HTTP error: {err}"
                ))
            })?;

        let total_bytes = response.content_length().or(artifact.size);
        let mut out_file = tokio::fs::File::create(&artifact_path)
            .await
            .map_err(|err| {
                DesktopWorkerError::download_failed(format!(
                    "Failed to create staged artifact file {}: {err}",
                    artifact_path.display()
                ))
            })?;
        let mut hasher = Sha256::new();
        let mut completed_bytes = 0u64;

        progress.set(Some(DesktopWorkerOperationProgress {
            kind: "core_download".to_string(),
            stage: "downloading".to_string(),
            completed_bytes: 0,
            total_bytes,
            message: Some(format!("Downloading StraviaWorker {}...", manifest.version)),
        }));

        while let Some(chunk) = response.chunk().await.map_err(|err| {
            DesktopWorkerError::download_failed(format!(
                "Error reading worker core download stream: {err}"
            ))
        })? {
            out_file.write_all(&chunk).await.map_err(|err| {
                DesktopWorkerError::download_failed(format!(
                    "Failed writing staged worker core chunk: {err}"
                ))
            })?;
            hasher.update(&chunk);
            completed_bytes = completed_bytes.saturating_add(chunk.len() as u64);
            progress.set(Some(DesktopWorkerOperationProgress {
                kind: "core_download".to_string(),
                stage: "downloading".to_string(),
                completed_bytes,
                total_bytes,
                message: Some(format!("Downloading StraviaWorker {}...", manifest.version)),
            }));
        }
        out_file.flush().await.map_err(|err| {
            DesktopWorkerError::download_failed(format!("Failed flushing staged artifact: {err}"))
        })?;
        drop(out_file);

        // Verify .minisig signature AND full-file SHA-256 digest before extraction.
        progress.set(Some(DesktopWorkerOperationProgress {
            kind: "core_download".to_string(),
            stage: "verifying".to_string(),
            completed_bytes,
            total_bytes,
            message: Some("Verifying Worker Runtime Minisign signature and SHA-256...".to_string()),
        }));

        let sig_bytes = fetch_bounded_bytes(&client, &artifact.signature_url, MAX_SIGNATURE_BYTES)
            .await
            .map_err(|err| {
                DesktopWorkerError::signature_verification_failed(format!(
                    "Failed to download artifact .minisig from {}: {err}",
                    artifact.signature_url
                ))
            })?;
        let sig_text = String::from_utf8(sig_bytes).map_err(|_| {
            DesktopWorkerError::signature_verification_failed(
                "Artifact .minisig signature is not valid UTF-8.",
            )
        })?;
        verify_minisign_file(&artifact_path, &sig_text, &self.config.minisign_public_key)?;

        let actual_sha256 = hex::encode(hasher.finalize());
        if actual_sha256 != expected_sha256 {
            return Err(DesktopWorkerError::sha256_mismatch(format!(
                "Worker core SHA-256 mismatch: expected {expected_sha256}, got {actual_sha256}."
            )));
        }

        // Safely extract into staging, set executable bit, promote to immutable version dir.
        progress.set(Some(DesktopWorkerOperationProgress {
            kind: "core_download".to_string(),
            stage: "extracting".to_string(),
            completed_bytes,
            total_bytes,
            message: Some(format!("Extracting StraviaWorker {}...", manifest.version)),
        }));

        let extracted_dir = staging.path().join("extracted");
        safe_extract_archive(
            &artifact_path,
            format,
            &extracted_dir,
            Some(&artifact.binary_rel_path),
        )?;

        let staged_binary = extracted_dir.join(&artifact.binary_rel_path);
        if !staged_binary.is_file() {
            return Err(DesktopWorkerError::invalid_archive(format!(
                "Worker core archive did not contain expected binary `{}`.",
                artifact.binary_rel_path
            )));
        }
        set_executable_permissions(&staged_binary)?;

        progress.set(Some(DesktopWorkerOperationProgress {
            kind: "core_download".to_string(),
            stage: "activating".to_string(),
            completed_bytes,
            total_bytes,
            message: Some(format!("Preparing StraviaWorker {}...", manifest.version)),
        }));

        let target_version_dir = layout.version_dir(&manifest.version)?;
        let replaced_backup_dir = promote_directory_atomic(&extracted_dir, &target_version_dir)?;

        let binary_path = target_version_dir.join(&artifact.binary_rel_path);
        let pointer = ActiveBinaryPointer {
            version: manifest.version,
            binary_rel_path: artifact.binary_rel_path.clone(),
            sha256: Some(actual_sha256),
            updated_at_ms: now_timestamp_ms(),
        };

        Ok(StagedCoreRelease {
            pointer,
            version_dir: target_version_dir,
            binary_path,
            replaced_backup_dir,
        })
    }

    pub(crate) fn stage_offline_core_package(
        &self,
        layout: &WorkerLayout,
        request: &OfflinePackageImportRequest,
        progress: &ProgressEmitter,
    ) -> Result<(StagedCoreRelease, ComponentProvenance), DesktopWorkerError> {
        let _reset = ProgressResetGuard::new(progress);
        let archive_path = PathBuf::from(&request.archive_path);
        if !archive_path.is_file() {
            return Err(DesktopWorkerError::invalid_archive(format!(
                "Offline package archive does not exist: {}",
                archive_path.display()
            )));
        }

        progress.set(Some(DesktopWorkerOperationProgress {
            kind: "offline_import".to_string(),
            stage: "verifying".to_string(),
            completed_bytes: 0,
            total_bytes: None,
            message: Some("Verifying offline StraviaWorker core Minisign signature...".to_string()),
        }));

        let sig_text =
            read_required_offline_signature(&archive_path, request.signature_path.as_deref())?;
        verify_minisign_file(&archive_path, &sig_text, &self.config.minisign_public_key)?;
        let archive_sha256 = sha256_hex_file(&archive_path)?;

        let format = ArchiveFormat::detect_from_path(&archive_path)?;
        let staging = StagingDirGuard::create_in(layout.runtime_root())?;
        let extracted_dir = staging.path().join("extracted");

        progress.set(Some(DesktopWorkerOperationProgress {
            kind: "offline_import".to_string(),
            stage: "extracting".to_string(),
            completed_bytes: 0,
            total_bytes: None,
            message: Some("Extracting verified offline StraviaWorker core package...".to_string()),
        }));

        let extracted_files = safe_extract_archive(&archive_path, format, &extracted_dir, None)?;
        let embedded_meta = read_optional_embedded_manifest(&extracted_dir)?;
        let version = resolve_offline_version(
            request.version.as_deref(),
            embedded_meta.as_ref().and_then(|m| m.version.as_deref()),
            &archive_path,
        )?;
        validate_single_segment(&version, "version")?;

        let binary_rel_path = resolve_core_binary_rel_path(
            &extracted_dir,
            &extracted_files,
            embedded_meta
                .as_ref()
                .and_then(|m| m.binary_rel_path.as_deref()),
        )?;
        let staged_binary = extracted_dir.join(&binary_rel_path);
        set_executable_permissions(&staged_binary)?;

        let target_version_dir = layout.version_dir(&version)?;
        let replaced_backup_dir = promote_directory_atomic(&extracted_dir, &target_version_dir)?;

        let now = now_timestamp_ms();
        let binary_path = target_version_dir.join(&binary_rel_path);
        let pointer = ActiveBinaryPointer {
            version: version.clone(),
            binary_rel_path,
            sha256: Some(archive_sha256.clone()),
            updated_at_ms: now,
        };
        let provenance = ComponentProvenance {
            source: "official_signed_minisign".to_string(),
            trusted_by_stravia_minisign: true,
            archive_sha256,
            imported_at_ms: now,
            upstream: None,
        };

        Ok((
            StagedCoreRelease {
                pointer,
                version_dir: target_version_dir,
                binary_path,
                replaced_backup_dir,
            },
            provenance,
        ))
    }

    /// 委托已安装的 Worker 执行与远程安装相同的构建准入、独立探针和原子激活。
    /// 调用方须保证侧车处于停机状态，避免两个进程同时操作组件账本。
    pub(crate) async fn import_offline_llama(
        layout: &WorkerLayout,
        request: &OfflinePackageImportRequest,
        progress: &ProgressEmitter,
    ) -> Result<OfflinePackageImportResult, DesktopWorkerError> {
        use stravia_worker_contract::{
            COMPONENT_ID_ENGINE_LLAMA,
            llama_builds::{LLAMA_ASSETS, LLAMA_BUILD},
        };
        #[derive(Deserialize)]
        struct ImportReceipt {
            component_id: String,
            version: String,
            variant: String,
            active_dir: String,
        }
        let _reset = ProgressResetGuard::new(progress);
        let binary = layout
            .read_active_binary()?
            .ok_or_else(|| DesktopWorkerError::worker_core_missing(layout.runtime_root()))?;
        let asset = LLAMA_ASSETS
            .iter()
            .find(|asset| {
                !asset.companion
                    && asset.os == std::env::consts::OS
                    && asset.arch == std::env::consts::ARCH
                    && request
                        .variant
                        .as_deref()
                        .is_none_or(|variant| variant == asset.variant)
            })
            .ok_or_else(|| {
                DesktopWorkerError::invalid_archive(
                    "No approved llama.cpp build for this system and backend.",
                )
            })?;
        if request.signature_path.is_some()
            || request
                .version
                .as_deref()
                .is_some_and(|version| version != LLAMA_BUILD)
        {
            return Err(DesktopWorkerError::invalid_archive(
                "Select the approved upstream llama.cpp archive without a separate signature.",
            ));
        }
        progress.set(Some(DesktopWorkerOperationProgress {
            kind: "offline_import".into(),
            stage: "verifying".into(),
            completed_bytes: 0,
            total_bytes: None,
            message: None,
        }));
        let output = tokio::process::Command::new(&binary.binary_path)
            .args([
                "component",
                "import",
                "--component",
                COMPONENT_ID_ENGINE_LLAMA,
                "--runtime-root",
            ])
            .arg(layout.runtime_root())
            .arg("--state-dir")
            .arg(layout.state_dir())
            .args([
                "--version",
                LLAMA_BUILD,
                "--variant",
                asset.variant,
                "--sha256",
                asset.sha256,
                "--json",
                "--",
            ])
            .arg(&request.archive_path)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|err| DesktopWorkerError::sidecar_spawn_failed(err.to_string()))?;
        if !output.status.success() {
            return Err(DesktopWorkerError::invalid_archive(
                "Worker could not verify or activate this llama.cpp archive. Check the Worker version, package and device.",
            ));
        }
        let receipt: ImportReceipt = serde_json::from_slice(&output.stdout).map_err(|_| {
            DesktopWorkerError::invalid_archive("Invalid component import response from Worker.")
        })?;
        if receipt.component_id != COMPONENT_ID_ENGINE_LLAMA
            || receipt.version != LLAMA_BUILD
            || receipt.variant != asset.variant
        {
            return Err(DesktopWorkerError::invalid_archive(
                "Worker returned a different engine build.",
            ));
        }
        Ok(OfflinePackageImportResult {
            package_kind: OfflinePackageKind::EngineLlama,
            version: receipt.version,
            variant: Some(receipt.variant),
            install_dir: receipt.active_dir,
            provenance: ComponentProvenance {
                source: "third_party_offline_import".into(),
                trusted_by_stravia_minisign: false,
                archive_sha256: asset.sha256.to_owned(),
                imported_at_ms: now_timestamp_ms(),
                upstream: Some("ggml-org/llama.cpp".into()),
            },
            core_install: None,
        })
    }

    pub(crate) fn import_offline_component(
        &self,
        layout: &WorkerLayout,
        request: &OfflinePackageImportRequest,
        progress: &ProgressEmitter,
    ) -> Result<OfflinePackageImportResult, DesktopWorkerError> {
        let _reset = ProgressResetGuard::new(progress);
        let archive_path = PathBuf::from(&request.archive_path);
        if !archive_path.is_file() {
            return Err(DesktopWorkerError::invalid_archive(format!(
                "Offline package archive does not exist: {}",
                archive_path.display()
            )));
        }

        let format = ArchiveFormat::detect_from_path(&archive_path)?;
        let require_minisign = matches!(request.package_kind, OfflinePackageKind::IrisBundle);

        if require_minisign {
            progress.set(Some(DesktopWorkerOperationProgress {
                kind: "offline_import".to_string(),
                stage: "verifying".to_string(),
                completed_bytes: 0,
                total_bytes: None,
                message: Some("Verifying EE iris-bundle Minisign signature...".to_string()),
            }));
            let sig_text =
                read_required_offline_signature(&archive_path, request.signature_path.as_deref())?;
            verify_minisign_file(&archive_path, &sig_text, &self.config.minisign_public_key)?;
        }

        let archive_sha256 = sha256_hex_file(&archive_path)?;
        let staging = StagingDirGuard::create_in(layout.runtime_root())?;
        let extracted_dir = staging.path().join("extracted");

        progress.set(Some(DesktopWorkerOperationProgress {
            kind: "offline_import".to_string(),
            stage: "extracting".to_string(),
            completed_bytes: 0,
            total_bytes: None,
            message: Some("Validating and extracting offline component package...".to_string()),
        }));

        let extracted_files = safe_extract_archive(&archive_path, format, &extracted_dir, None)?;
        let embedded_meta = read_optional_embedded_manifest(&extracted_dir)?;
        let version = resolve_offline_version(
            request.version.as_deref(),
            embedded_meta.as_ref().and_then(|m| m.version.as_deref()),
            &archive_path,
        )?;
        validate_single_segment(&version, "version")?;

        let (component_name, variant, dir_name, provenance) = match request.package_kind {
            OfflinePackageKind::IrisBundle => {
                validate_iris_bundle_structure(&extracted_files)?;
                let now = now_timestamp_ms();
                let provenance = ComponentProvenance {
                    source: "official_signed_minisign".to_string(),
                    trusted_by_stravia_minisign: true,
                    archive_sha256,
                    imported_at_ms: now,
                    upstream: None,
                };
                ("iris-bundle", None, version.clone(), provenance)
            }
            OfflinePackageKind::EngineAudio => {
                validate_engine_audio_structure(&extracted_files)?;
                let variant = request
                    .variant
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| embedded_meta.as_ref().and_then(|m| m.variant.as_deref()))
                    .unwrap_or("cpu")
                    .to_string();
                validate_single_segment(&variant, "variant")?;
                let dir_name = format!("{version}-{variant}");
                validate_single_segment(&dir_name, "version_dir_name")?;
                let now = now_timestamp_ms();
                let provenance = ComponentProvenance {
                    source: "third_party_offline_import".to_string(),
                    trusted_by_stravia_minisign: false,
                    archive_sha256,
                    imported_at_ms: now,
                    upstream: Some("0xShug0/audio.cpp".to_string()),
                };
                ("engine-audio", Some(variant), dir_name, provenance)
            }
            OfflinePackageKind::WorkerCore | OfflinePackageKind::EngineLlama => {
                return Err(DesktopWorkerError::invalid_archive(
                    "This component requires a dedicated installer.",
                ));
            }
        };

        // Write provenance.json inside the immutable component directory before promoting.
        let provenance_path = extracted_dir.join("provenance.json");
        let provenance_bytes = serde_json::to_vec_pretty(&provenance).map_err(|err| {
            DesktopWorkerError::invalid_archive(format!("Failed to serialize provenance: {err}"))
        })?;
        fs::write(&provenance_path, provenance_bytes).map_err(|err| {
            DesktopWorkerError::invalid_archive(format!(
                "Failed to write component provenance metadata: {err}"
            ))
        })?;

        let target_dir = layout.component_version_dir(component_name, &dir_name)?;
        let replaced_backup_dir = promote_directory_atomic(&extracted_dir, &target_dir)?;

        if let Err(err) = update_components_active_manifest(
            layout,
            component_name,
            ComponentActiveEntry {
                version: version.clone(),
                variant: variant.clone(),
                dir_name,
                provenance: Some(provenance.clone()),
                metadata: BTreeMap::new(),
            },
        ) {
            if let Some(backup_dir) = replaced_backup_dir.as_ref()
                && backup_dir.exists()
            {
                if target_dir.exists()
                    && let Err(rm_err) = fs::remove_dir_all(&target_dir)
                {
                    tracing::warn!(
                        path = %target_dir.display(),
                        error = %rm_err,
                        "failed to remove component directory before restoring backup"
                    );
                }
                if let Err(restore_err) = fs::rename(backup_dir, &target_dir) {
                    tracing::warn!(
                        backup = %backup_dir.display(),
                        target = %target_dir.display(),
                        error = %restore_err,
                        "failed to restore previous component directory backup"
                    );
                }
            }
            return Err(err);
        }

        if let Some(backup_dir) = replaced_backup_dir.as_ref()
            && backup_dir.exists()
            && let Err(error) = fs::remove_dir_all(backup_dir)
        {
            tracing::warn!(
                path = %backup_dir.display(),
                %error,
                "failed to clean up replaced component backup directory"
            );
        }

        Ok(OfflinePackageImportResult {
            package_kind: request.package_kind,
            version,
            variant,
            install_dir: target_dir.to_string_lossy().into_owned(),
            provenance,
            core_install: None,
        })
    }
}

#[derive(Deserialize)]
struct EmbeddedPackageManifest {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    binary_rel_path: Option<String>,
}

fn read_optional_embedded_manifest(
    extracted_dir: &Path,
) -> Result<Option<EmbeddedPackageManifest>, DesktopWorkerError> {
    let manifest_path = extracted_dir.join("manifest.json");
    if !manifest_path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(&manifest_path).map_err(|err| {
        DesktopWorkerError::invalid_archive(format!("Failed to read embedded manifest.json: {err}"))
    })?;
    let parsed: EmbeddedPackageManifest = serde_json::from_slice(&bytes).map_err(|err| {
        DesktopWorkerError::invalid_archive(format!(
            "Failed to parse embedded manifest.json: {err}"
        ))
    })?;
    Ok(Some(parsed))
}

fn resolve_offline_version(
    explicit: Option<&str>,
    embedded: Option<&str>,
    archive_path: &Path,
) -> Result<String, DesktopWorkerError> {
    if let Some(v) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(v.to_string());
    }
    if let Some(v) = embedded.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(v.to_string());
    }
    let file_name = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let stem = file_name
        .strip_suffix(".tar.gz")
        .or_else(|| file_name.strip_suffix(".tgz"))
        .or_else(|| file_name.strip_suffix(".zip"))
        .unwrap_or(file_name)
        .trim();
    if stem.is_empty() {
        return Err(DesktopWorkerError::invalid_archive(
            "Unable to determine package version; provide `version` or embed `manifest.json`.",
        ));
    }
    Ok(stem.to_string())
}

fn resolve_core_binary_rel_path(
    extracted_dir: &Path,
    extracted_files: &[PathBuf],
    embedded_rel_path: Option<&str>,
) -> Result<String, DesktopWorkerError> {
    if let Some(rel) = embedded_rel_path.map(str::trim).filter(|s| !s.is_empty()) {
        validate_relative_subpath(rel, "binary_rel_path")?;
        if extracted_dir.join(rel).is_file() {
            return Ok(rel.to_string());
        }
        return Err(DesktopWorkerError::invalid_archive(format!(
            "Embedded manifest binary_rel_path `{rel}` was not found in archive."
        )));
    }

    let expected_names: &[&str] = if cfg!(windows) {
        &["stravia-worker.exe", "stravia-worker"]
    } else {
        &["stravia-worker", "stravia-worker.exe"]
    };

    for candidate in extracted_files {
        if let Some(name) = candidate.file_name().and_then(|n| n.to_str())
            && expected_names.contains(&name)
            && extracted_dir.join(candidate).is_file()
        {
            return Ok(candidate.to_string_lossy().into_owned());
        }
    }

    Err(DesktopWorkerError::invalid_archive(
        "Offline worker core archive does not contain a `stravia-worker` executable.",
    ))
}

fn validate_iris_bundle_structure(extracted_files: &[PathBuf]) -> Result<(), DesktopWorkerError> {
    let has_manifest_or_runtime = extracted_files.iter().any(|path| {
        path == Path::new("manifest.json")
            || path
                .components()
                .next()
                .is_some_and(|c| c == Component::Normal("runtime".as_ref()))
    });
    if !has_manifest_or_runtime {
        return Err(DesktopWorkerError::invalid_archive(
            "EE iris-bundle archive must contain `manifest.json` or a `runtime/` directory.",
        ));
    }
    Ok(())
}

fn validate_engine_audio_structure(extracted_files: &[PathBuf]) -> Result<(), DesktopWorkerError> {
    let has_audio_lib = extracted_files.iter().any(|path| {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let lower = name.to_ascii_lowercase();
        lower.contains("audiocpp")
            && (lower.ends_with(".so")
                || lower.contains(".so.")
                || lower.ends_with(".dylib")
                || lower.ends_with(".dll"))
    });
    if !has_audio_lib {
        return Err(DesktopWorkerError::invalid_archive(
            "Third-party engine-audio archive must contain a `libaudiocpp` / `audiocpp` shared library (.so, .dylib, or .dll).",
        ));
    }
    Ok(())
}

fn read_required_offline_signature(
    archive_path: &Path,
    explicit_sig_path: Option<&str>,
) -> Result<String, DesktopWorkerError> {
    let sig_path = match explicit_sig_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(format!("{}.minisig", archive_path.display())),
    };
    if !sig_path.is_file() {
        return Err(DesktopWorkerError::offline_signature_required(format!(
            "Official Minisign signature file is required for this package (missing {}).",
            sig_path.display()
        )));
    }
    fs::read_to_string(&sig_path).map_err(|err| {
        DesktopWorkerError::signature_verification_failed(format!(
            "Failed to read offline signature {}: {err}",
            sig_path.display()
        ))
    })
}

fn update_components_active_manifest(
    layout: &WorkerLayout,
    component_name: &str,
    entry: ComponentActiveEntry,
) -> Result<(), DesktopWorkerError> {
    let components_dir = layout.components_dir();
    fs::create_dir_all(&components_dir).map_err(|err| {
        DesktopWorkerError::download_failed(format!(
            "Failed to create components directory {}: {err}",
            components_dir.display()
        ))
    })?;
    let active_path = layout.components_active_pointer_path();
    let mut manifest: ComponentsActiveManifest = match fs::read(&active_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|err| {
            DesktopWorkerError::invalid_active_pointer(format!("Invalid component registry: {err}"))
        })?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => ComponentsActiveManifest::default(),
        Err(err) => {
            return Err(DesktopWorkerError::invalid_active_pointer(format!(
                "Failed to read {}: {err}",
                active_path.display()
            )));
        }
    };
    manifest
        .components
        .insert(component_name.to_string(), entry);
    manifest.updated_at_ms = now_timestamp_ms();

    let payload = serde_json::to_vec_pretty(&manifest).map_err(|err| {
        DesktopWorkerError::invalid_active_pointer(format!(
            "Failed to serialize components active.json: {err}"
        ))
    })?;
    let mut temp = tempfile::NamedTempFile::new_in(&components_dir).map_err(|err| {
        DesktopWorkerError::download_failed(format!(
            "Failed to create temp file in {}: {err}",
            components_dir.display()
        ))
    })?;
    temp.write_all(&payload).map_err(|err| {
        DesktopWorkerError::download_failed(format!("Failed to write temp active.json: {err}"))
    })?;
    temp.as_file().sync_all().map_err(|err| {
        DesktopWorkerError::download_failed(format!("Failed to fsync temp active.json: {err}"))
    })?;
    temp.persist(&active_path).map_err(|err| {
        DesktopWorkerError::download_failed(format!(
            "Failed to persist {}: {}",
            active_path.display(),
            err.error
        ))
    })?;
    Ok(())
}

async fn fetch_bounded_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    if let Some(len) = response.content_length()
        && len as usize > max_bytes
    {
        anyhow::bail!("response exceeds {max_bytes} byte limit");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            anyhow::bail!("response exceeds {max_bytes} byte limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// [`WorkerCoreProvider`] implementation that resolves an already-installed core binary
/// directly from `<runtime-root>/worker-bin/active.json` or lazily downloads, verifies,
/// promotes, and activates the latest signed release when absent.
pub(crate) struct LazyDownloadCoreProvider {
    distribution: WorkerDistributionService,
    host_bridge: Arc<dyn SidecarHostBridge>,
    progress: ProgressEmitter,
}

impl LazyDownloadCoreProvider {
    pub(crate) fn new(
        distribution: WorkerDistributionService,
        host_bridge: Arc<dyn SidecarHostBridge>,
        state: Arc<RwLock<DesktopWorkerState>>,
        event_sink: Arc<dyn StateEventSink>,
    ) -> Self {
        Self {
            distribution,
            host_bridge,
            progress: ProgressEmitter::new(state, event_sink),
        }
    }
}

#[async_trait]
impl WorkerCoreProvider for LazyDownloadCoreProvider {
    async fn ensure_core_binary(
        &self,
        layout: &WorkerLayout,
    ) -> Result<ResolvedActiveBinary, DesktopWorkerError> {
        if let Some(existing) = layout.read_active_binary()? {
            return Ok(existing);
        }

        let channel = self.host_bridge.current_update_channel().await;
        let proxy = self
            .host_bridge
            .resolve_outbound_proxy()
            .await
            .map_err(DesktopWorkerError::download_failed)?;

        let staged = self
            .distribution
            .download_and_stage_core(layout, channel, &proxy, &self.progress)
            .await?;

        if let Err(err) = layout.write_active_pointer(&staged.pointer) {
            staged.restore_backup();
            return Err(DesktopWorkerError::download_failed(err.to_string()));
        }
        staged.cleanup_backup();

        Ok(ResolvedActiveBinary {
            version: staged.pointer.version,
            version_dir: staged.version_dir,
            binary_path: staged.binary_path,
            sha256: staged.pointer.sha256,
        })
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::io::Write;

    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use flate2::{Compression, write::GzEncoder};
    use zip::write::SimpleFileOptions;

    pub(crate) struct TestMinisignKeypair {
        key_id: [u8; 8],
        keypair: Ed25519KeyPair,
        public_key_b64: String,
    }

    impl TestMinisignKeypair {
        pub(crate) fn from_seed(seed: [u8; 32], key_id: [u8; 8]) -> Self {
            let keypair = Ed25519KeyPair::from_seed_unchecked(&seed).expect("valid ed25519 seed");
            let mut raw_pub = Vec::with_capacity(42);
            raw_pub.extend_from_slice(b"Ed");
            raw_pub.extend_from_slice(&key_id);
            raw_pub.extend_from_slice(keypair.public_key().as_ref());
            let public_key_b64 = STANDARD.encode(&raw_pub);
            Self {
                key_id,
                keypair,
                public_key_b64,
            }
        }

        pub(crate) fn public_key(&self) -> &str {
            &self.public_key_b64
        }

        pub(crate) fn sign(&self, message: &[u8]) -> String {
            use blake2::{Blake2b512, Digest as _};
            let prehash = Blake2b512::digest(message);
            let sig = self.keypair.sign(prehash.as_slice());
            let mut sig_line_bytes = Vec::with_capacity(74);
            sig_line_bytes.extend_from_slice(b"ED");
            sig_line_bytes.extend_from_slice(&self.key_id);
            sig_line_bytes.extend_from_slice(sig.as_ref());

            let trusted_comment = "timestamp:1700000000\tfile:test\tprehashed";
            let mut global_msg = Vec::with_capacity(64 + trusted_comment.len());
            global_msg.extend_from_slice(sig.as_ref());
            global_msg.extend_from_slice(trusted_comment.as_bytes());
            let global_sig = self.keypair.sign(&global_msg);

            format!(
                "untrusted comment: signature from test worker runtime key\n{}\ntrusted comment: {}\n{}",
                STANDARD.encode(&sig_line_bytes),
                trusted_comment,
                STANDARD.encode(global_sig.as_ref()),
            )
        }
    }

    pub(crate) fn build_tar_gz_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, *path, *content)
                .expect("append tar entry");
        }
        let encoder = builder.into_inner().expect("finish tar");
        encoder.finish().expect("finish gzip")
    }

    pub(crate) fn build_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default();
            for (path, content) in entries {
                writer.start_file(*path, opts).expect("start zip entry");
                writer.write_all(content).expect("write zip entry");
            }
            writer.finish().expect("finish zip");
        }
        cursor.into_inner()
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::*, *};
    use crate::worker_sidecar::{DesktopWorkerProcessState, DiskUsageBreakdown};

    struct NoopEventSink;
    impl StateEventSink for NoopEventSink {
        fn emit_state_changed(&self, _state: &DesktopWorkerState) {}
    }

    fn dummy_progress(layout: &WorkerLayout) -> ProgressEmitter {
        let state = Arc::new(RwLock::new(DesktopWorkerState {
            enabled: false,
            process_state: DesktopWorkerProcessState::Stopped,
            worker_id: None,
            installed_core_version: None,
            runtime_root: layout.runtime_root().to_string_lossy().into_owned(),
            disk_usage_breakdown: DiskUsageBreakdown::default(),
            last_exit_error: None,
            log_path: layout.log_file_path().to_string_lossy().into_owned(),
            consecutive_crash_count: 0,
            operation_progress: None,
        }));
        ProgressEmitter::new(state, Arc::new(NoopEventSink))
    }

    #[test]
    fn embedded_worker_runtime_key_is_valid_and_distinct_from_desktop_and_plugin_keys() {
        parse_minisign_public_key(OFFICIAL_WORKER_RUNTIME_MINISIGN_PUBLIC_KEY)
            .expect("embedded worker runtime minisign public key must parse");

        // Must differ from ADR-0039 Desktop updater key in tauri.conf.json.
        let tauri_conf =
            fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json"))
                .expect("read tauri.conf.json");
        assert!(
            !tauri_conf.contains(OFFICIAL_WORKER_RUNTIME_MINISIGN_PUBLIC_KEY),
            "Worker runtime Minisign key must not reuse Desktop updater key"
        );
    }

    #[test]
    fn minisign_verify_accepts_valid_signature_and_rejects_tampering() {
        let kp = TestMinisignKeypair::from_seed([7u8; 32], *b"TESTKEY1");
        let payload = b"stravia-worker-core-payload";
        let sig = kp.sign(payload);

        verify_minisign_bytes(payload, &sig, kp.public_key()).expect("valid signature");

        let tampered_payload = b"stravia-worker-core-payloaD";
        let err = verify_minisign_bytes(tampered_payload, &sig, kp.public_key())
            .expect_err("tampered payload must fail");
        assert_eq!(err.code, "SIGNATURE_VERIFICATION_FAILED");

        let other_kp = TestMinisignKeypair::from_seed([9u8; 32], *b"TESTKEY2");
        let err = verify_minisign_bytes(payload, &sig, other_kp.public_key())
            .expect_err("wrong public key must fail");
        assert_eq!(err.code, "SIGNATURE_VERIFICATION_FAILED");
    }

    #[test]
    fn safe_extract_blocks_zip_path_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip_path = dir.path().join("evil.zip");
        let zip_bytes = build_zip_bytes(&[("../../escape.txt", b"pwned")]);
        fs::write(&zip_path, zip_bytes).expect("write evil zip");

        let dest = dir.path().join("dest");
        let err = safe_extract_archive(&zip_path, ArchiveFormat::Zip, &dest, None)
            .expect_err("path traversal zip must be rejected");
        assert_eq!(err.code, "ARCHIVE_PATH_TRAVERSAL");
        assert!(!dir.path().join("escape.txt").exists());
    }

    #[test]
    fn offline_import_rejects_unsigned_core_and_iris_bundle_and_accepts_third_party_engine_audio() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = WorkerLayout::new(
            dir.path().join("worker-runtime"),
            dir.path().join("worker-state"),
        );
        let kp = TestMinisignKeypair::from_seed([11u8; 32], *b"OFFLINE1");
        let cfg = WorkerDistributionConfig {
            minisign_public_key: kp.public_key().to_string(),
            ..Default::default()
        };
        let svc = WorkerDistributionService::new(cfg);
        let progress = dummy_progress(&layout);

        // 1. Unsigned core package -> hard rejected.
        let core_archive = dir.path().join("worker-core-0.2.0.tar.gz");
        fs::write(
            &core_archive,
            build_tar_gz_bytes(&[("stravia-worker", b"#!/bin/sh\nexit 0\n")]),
        )
        .expect("write core archive");
        let err = svc
            .stage_offline_core_package(
                &layout,
                &OfflinePackageImportRequest {
                    package_kind: OfflinePackageKind::WorkerCore,
                    archive_path: core_archive.to_string_lossy().into_owned(),
                    signature_path: None,
                    version: Some("0.2.0".to_string()),
                    variant: None,
                    drain_mode: CoreUpdateDrainMode::Graceful,
                },
                &progress,
            )
            .expect_err("unsigned core must be rejected");
        assert_eq!(err.code, "OFFLINE_SIGNATURE_REQUIRED");

        // 2. Unsigned EE iris-bundle -> hard rejected.
        let iris_archive = dir.path().join("iris-bundle-1.0.0.tar.gz");
        let iris_bytes = build_tar_gz_bytes(&[
            ("manifest.json", br#"{"version":"1.0.0"}"#),
            ("runtime/iris-remote-worker", b"elf"),
        ]);
        fs::write(&iris_archive, &iris_bytes).expect("write iris archive");
        let err = svc
            .import_offline_component(
                &layout,
                &OfflinePackageImportRequest {
                    package_kind: OfflinePackageKind::IrisBundle,
                    archive_path: iris_archive.to_string_lossy().into_owned(),
                    signature_path: None,
                    version: Some("1.0.0".to_string()),
                    variant: None,
                    drain_mode: CoreUpdateDrainMode::Graceful,
                },
                &progress,
            )
            .expect_err("unsigned iris-bundle must be rejected");
        assert_eq!(err.code, "OFFLINE_SIGNATURE_REQUIRED");

        // Signed EE iris-bundle -> accepted with official provenance.
        let iris_sig = dir.path().join("iris-bundle-1.0.0.tar.gz.minisig");
        fs::write(&iris_sig, kp.sign(&iris_bytes)).expect("write iris sig");
        let iris_res = svc
            .import_offline_component(
                &layout,
                &OfflinePackageImportRequest {
                    package_kind: OfflinePackageKind::IrisBundle,
                    archive_path: iris_archive.to_string_lossy().into_owned(),
                    signature_path: None,
                    version: Some("1.0.0".to_string()),
                    variant: None,
                    drain_mode: CoreUpdateDrainMode::Graceful,
                },
                &progress,
            )
            .expect("signed iris-bundle must succeed");
        assert!(iris_res.provenance.trusted_by_stravia_minisign);
        assert_eq!(iris_res.provenance.source, "official_signed_minisign");

        // 3. Third-party engine-audio without libaudiocpp -> rejected as invalid archive.
        let bad_audio = dir.path().join("bad-audio.zip");
        fs::write(&bad_audio, build_zip_bytes(&[("README.txt", b"not a lib")]))
            .expect("write bad audio");
        let err = svc
            .import_offline_component(
                &layout,
                &OfflinePackageImportRequest {
                    package_kind: OfflinePackageKind::EngineAudio,
                    archive_path: bad_audio.to_string_lossy().into_owned(),
                    signature_path: None,
                    version: Some("0.5.0".to_string()),
                    variant: Some("cpu".to_string()),
                    drain_mode: CoreUpdateDrainMode::Graceful,
                },
                &progress,
            )
            .expect_err("invalid engine-audio archive must be rejected");
        assert_eq!(err.code, "INVALID_ARCHIVE");

        // 4. Valid third-party engine-audio -> accepted without Minisign, records provenance.
        let good_audio = dir.path().join("audio-0.5.0-linux-x86_64-cpu.zip");
        fs::write(
            &good_audio,
            build_zip_bytes(&[("lib/libaudiocpp.so", b"fake-so-binary")]),
        )
        .expect("write good audio");
        let audio_res = svc
            .import_offline_component(
                &layout,
                &OfflinePackageImportRequest {
                    package_kind: OfflinePackageKind::EngineAudio,
                    archive_path: good_audio.to_string_lossy().into_owned(),
                    signature_path: None,
                    version: Some("0.5.0".to_string()),
                    variant: Some("cpu".to_string()),
                    drain_mode: CoreUpdateDrainMode::Graceful,
                },
                &progress,
            )
            .expect("valid third-party engine-audio must succeed");
        assert!(!audio_res.provenance.trusted_by_stravia_minisign);
        assert_eq!(audio_res.provenance.source, "third_party_offline_import");
        assert_eq!(
            audio_res.provenance.upstream.as_deref(),
            Some("0xShug0/audio.cpp")
        );

        let active_raw =
            fs::read_to_string(layout.components_active_pointer_path()).expect("read active.json");
        let active: ComponentsActiveManifest =
            serde_json::from_str(&active_raw).expect("parse components active.json");
        assert!(active.components.contains_key("iris-bundle"));
        assert!(active.components.contains_key("engine-audio"));
        assert_eq!(active.components["engine-audio"].dir_name, "0.5.0-cpu");
        assert!(
            PathBuf::from(&audio_res.install_dir)
                .join("provenance.json")
                .is_file()
        );
    }
}
