use std::{
    collections::HashSet,
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{DesktopWorkerError, DesktopWorkerOperationProgress, DiskUsageBreakdown, WorkerLayout};

const COPY_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStoragePurgeScope {
    WorkerCore,
    EngineAudio,
    EngineLlama,
    IrisBundle,
    Models,
    WorkerState,
}

/// Computes real-time disk usage for each worker storage tier.
/// Missing directories evaluate to `0`; symlinks (including broken symlinks) are skipped.
pub(crate) fn compute_disk_usage_breakdown(layout: &WorkerLayout) -> DiskUsageBreakdown {
    DiskUsageBreakdown {
        worker_core: directory_size_bytes(&layout.worker_bin_dir()),
        engine_audio: directory_size_bytes(&layout.engine_audio_dir()),
        engine_llama: directory_size_bytes(&layout.engine_llama_dir()),
        iris_bundle: directory_size_bytes(&layout.iris_bundle_dir()),
        models: directory_size_bytes(&layout.models_dir()),
        worker_state: directory_size_bytes(layout.state_dir()),
    }
}

/// Iteratively sums regular file bytes under `root`, skipping symlinks and missing paths.
pub(crate) fn directory_size_bytes(root: &Path) -> u64 {
    let meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(_) => return 0,
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.file_type().is_file() {
        return meta.len();
    }
    if !meta.file_type().is_dir() {
        return 0;
    }

    let mut total: u64 = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file()
                && let Ok(meta) = entry.metadata()
            {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

pub(crate) trait DiskSpaceChecker: Send + Sync {
    fn available_bytes(&self, path: &Path) -> io::Result<u64>;
}

#[derive(Default)]
pub(crate) struct SystemDiskSpaceChecker;

impl DiskSpaceChecker for SystemDiskSpaceChecker {
    fn available_bytes(&self, path: &Path) -> io::Result<u64> {
        available_disk_space_bytes(path)
    }
}

#[cfg(unix)]
fn available_disk_space_bytes(path: &Path) -> io::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        )
    })?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    let block_size = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.f_bavail as u64).saturating_mul(block_size))
}

#[cfg(target_os = "windows")]
fn available_disk_space_bytes(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_bytes_available: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_bytes_available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(free_bytes_available)
}

#[cfg(not(any(unix, target_os = "windows")))]
fn available_disk_space_bytes(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free disk space inspection is unsupported on this platform",
    ))
}

#[derive(Clone, Debug)]
pub(crate) struct ValidatedMigrationTarget {
    pub target_path: PathBuf,
    pub probe_dir: PathBuf,
    pub target_existed_empty: bool,
}

/// Validates a target `<runtime-root>` path prior to stopping the sidecar.
pub(crate) fn validate_migration_target(
    source: &Path,
    raw_target: &str,
) -> Result<ValidatedMigrationTarget, DesktopWorkerError> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return Err(DesktopWorkerError::invalid_migration_target(
            "Target runtime root path must not be empty.",
        ));
    }

    let target = PathBuf::from(trimmed);
    let norm_source = normalize_path_for_comparison(source)?;
    let norm_target = normalize_path_for_comparison(&target)?;

    if norm_target == norm_source {
        return Err(DesktopWorkerError::invalid_migration_target(
            "Target runtime root must be different from the current runtime root.",
        ));
    }
    if norm_target.starts_with(&norm_source) {
        return Err(DesktopWorkerError::invalid_migration_target(
            "Target runtime root cannot be a subdirectory of the current runtime root.",
        ));
    }

    let (probe_dir, target_existed_empty) = match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(DesktopWorkerError::invalid_migration_target(format!(
                    "Target path {} already exists and is not a directory.",
                    target.display()
                )));
            }
            let mut entries = fs::read_dir(&target).map_err(|err| {
                DesktopWorkerError::invalid_migration_target(format!(
                    "Failed to inspect target directory {}: {err}",
                    target.display()
                ))
            })?;
            if entries.next().is_some() {
                return Err(DesktopWorkerError::invalid_migration_target(format!(
                    "Target directory {} must be empty before migration.",
                    target.display()
                )));
            }
            (target.clone(), true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let ancestor = nearest_existing_ancestor(&target).ok_or_else(|| {
                DesktopWorkerError::invalid_migration_target(format!(
                    "No existing parent directory found for target path {}.",
                    target.display()
                ))
            })?;
            if !ancestor.is_dir() {
                return Err(DesktopWorkerError::invalid_migration_target(format!(
                    "Parent path {} is not a directory.",
                    ancestor.display()
                )));
            }
            (ancestor, false)
        }
        Err(err) => {
            return Err(DesktopWorkerError::invalid_migration_target(format!(
                "Failed to inspect target path {}: {err}",
                target.display()
            )));
        }
    };

    // Probe writability without leaving artifacts behind.
    tempfile::NamedTempFile::new_in(&probe_dir).map_err(|err| {
        DesktopWorkerError::invalid_migration_target(format!(
            "Target path {} is not writable: {err}",
            target.display()
        ))
    })?;

    Ok(ValidatedMigrationTarget {
        target_path: target,
        probe_dir,
        target_existed_empty,
    })
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = path.parent()?;
    loop {
        if current.exists() {
            return Some(current.to_path_buf());
        }
        current = current.parent()?;
    }
}

fn normalize_path_for_comparison(path: &Path) -> Result<PathBuf, DesktopWorkerError> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| {
                DesktopWorkerError::invalid_migration_target(format!(
                    "Failed to resolve current working directory: {err}"
                ))
            })?
            .join(path)
    };

    let mut lexical = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::Prefix(prefix) => lexical.push(prefix.as_os_str()),
            Component::RootDir => lexical.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                lexical.pop();
            }
            Component::Normal(part) => lexical.push(part),
        }
    }

    // Canonicalize the longest existing prefix so symlinks (e.g. /var -> /private/var on macOS)
    // compare identically for self/descendant detection.
    let mut existing = lexical.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        }
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }

    let mut resolved = fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct MigrationTransferOptions {
    pub force_cross_fs_copy: bool,
    #[cfg(test)]
    pub fail_copy_after_files: Option<usize>,
    #[cfg(test)]
    pub corrupt_target_after_copy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TransferOutcome {
    EmptySourceCreated,
    Renamed,
    CopiedAndVerified,
}

pub(crate) fn transfer_runtime_root<F>(
    source: &Path,
    validated: &ValidatedMigrationTarget,
    options: &MigrationTransferOptions,
    mut on_progress: F,
) -> Result<TransferOutcome, DesktopWorkerError>
where
    F: FnMut(DesktopWorkerOperationProgress),
{
    let target = &validated.target_path;

    if !source.exists() {
        fs::create_dir_all(target).map_err(|err| {
            DesktopWorkerError::migration_failed(format!(
                "Failed to create target runtime root {}: {err}",
                target.display()
            ))
        })?;
        return Ok(TransferOutcome::EmptySourceCreated);
    }

    if !options.force_cross_fs_copy {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                DesktopWorkerError::migration_failed(format!(
                    "Failed to create target parent directory {}: {err}",
                    parent.display()
                ))
            })?;
        }
        // On Windows (and some Unix filesystems), renaming a directory onto an existing
        // empty directory fails. Remove the empty target right before rename and restore
        // it if rename fails.
        if validated.target_existed_empty {
            fs::remove_dir(target).map_err(|err| {
                DesktopWorkerError::migration_failed(format!(
                    "Failed to prepare empty target directory {}: {err}",
                    target.display()
                ))
            })?;
        }

        match fs::rename(source, target) {
            Ok(()) => {
                let total = directory_size_bytes(target);
                on_progress(DesktopWorkerOperationProgress {
                    kind: "migration".to_string(),
                    stage: "renamed".to_string(),
                    completed_bytes: total,
                    total_bytes: Some(total),
                    message: Some(
                        "Moved runtime root atomically on the same filesystem.".to_string(),
                    ),
                });
                return Ok(TransferOutcome::Renamed);
            }
            Err(err) if is_cross_device_error(&err) => {
                if validated.target_existed_empty
                    && let Err(restore_err) = fs::create_dir_all(target)
                {
                    tracing::warn!(
                        target = %target.display(),
                        error = %restore_err,
                        "failed to restore empty target directory after EXDEV"
                    );
                }
                tracing::info!(
                    source = %source.display(),
                    target = %target.display(),
                    "same-filesystem rename returned EXDEV; falling back to verified recursive copy"
                );
            }
            Err(err) => {
                if validated.target_existed_empty
                    && let Err(restore_err) = fs::create_dir_all(target)
                {
                    tracing::warn!(
                        target = %target.display(),
                        error = %restore_err,
                        "failed to restore empty target directory after rename failure"
                    );
                }
                return Err(DesktopWorkerError::migration_failed(format!(
                    "Failed to move runtime root from {} to {}: {err}",
                    source.display(),
                    target.display()
                )));
            }
        }
    }

    copy_and_verify_runtime_root(source, target, options, on_progress)?;
    Ok(TransferOutcome::CopiedAndVerified)
}

fn is_cross_device_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(unix)]
    {
        if err.raw_os_error() == Some(libc::EXDEV) {
            return true;
        }
    }
    #[cfg(target_os = "windows")]
    {
        // ERROR_NOT_SAME_DEVICE = 17
        if err.raw_os_error() == Some(17) {
            return true;
        }
    }
    false
}

struct FileCopyRecord {
    rel_path: PathBuf,
    expected_sha256: [u8; 32],
}

fn copy_and_verify_runtime_root<F>(
    source: &Path,
    target: &Path,
    options: &MigrationTransferOptions,
    mut on_progress: F,
) -> Result<(), DesktopWorkerError>
where
    F: FnMut(DesktopWorkerOperationProgress),
{
    let mut dirs_to_create: Vec<PathBuf> = Vec::new();
    let mut files_to_copy: Vec<(PathBuf, u64)> = Vec::new();
    #[cfg(unix)]
    let mut engine_links = Vec::new();
    let mut total_bytes: u64 = 0;

    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let abs_dir = if rel_dir.as_os_str().is_empty() {
            source.to_path_buf()
        } else {
            source.join(&rel_dir)
        };
        let entries = fs::read_dir(&abs_dir).map_err(|err| {
            DesktopWorkerError::migration_failed(format!(
                "Failed to read source directory {}: {err}",
                abs_dir.display()
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                DesktopWorkerError::migration_failed(format!(
                    "Failed to enumerate source directory {}: {err}",
                    abs_dir.display()
                ))
            })?;
            let file_type = entry.file_type().map_err(|err| {
                DesktopWorkerError::migration_failed(format!(
                    "Failed to inspect {}: {err}",
                    entry.path().display()
                ))
            })?;
            if file_type.is_symlink() {
                // 已认证的运行库通过同目录 SONAME 链接装载。只接受单文件名，
                // 不跟随源路径链接，待普通文件均校验完后才在新目录重建。
                #[cfg(unix)]
                if rel_dir
                    .strip_prefix(super::WORKER_COMPONENTS_DIR_NAME)
                    .is_ok_and(|path| {
                        path.starts_with(stravia_worker_contract::COMPONENT_ID_ENGINE_LLAMA)
                    })
                {
                    let link = fs::read_link(entry.path())
                        .map_err(|err| DesktopWorkerError::migration_failed(err.to_string()))?;
                    if link.file_name() != Some(link.as_os_str()) {
                        return Err(DesktopWorkerError::migration_failed(
                            "Invalid llama.cpp library link",
                        ));
                    }
                    engine_links.push((rel_dir.join(entry.file_name()), link));
                }
                continue;
            }
            let rel_path = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(entry.file_name())
            } else {
                rel_dir.join(entry.file_name())
            };
            if file_type.is_dir() {
                dirs_to_create.push(rel_path.clone());
                stack.push(rel_path);
            } else if file_type.is_file() {
                let len = entry
                    .metadata()
                    .map_err(|err| {
                        DesktopWorkerError::migration_failed(format!(
                            "Failed to read metadata for {}: {err}",
                            entry.path().display()
                        ))
                    })?
                    .len();
                total_bytes = total_bytes.saturating_add(len);
                files_to_copy.push((rel_path, len));
            }
        }
    }

    fs::create_dir_all(target).map_err(|err| {
        DesktopWorkerError::migration_failed(format!(
            "Failed to create target directory {}: {err}",
            target.display()
        ))
    })?;
    for rel_dir in &dirs_to_create {
        fs::create_dir_all(target.join(rel_dir)).map_err(|err| {
            DesktopWorkerError::migration_failed(format!(
                "Failed to create target subdirectory {}: {err}",
                target.join(rel_dir).display()
            ))
        })?;
    }

    let total_files = files_to_copy.len();
    on_progress(DesktopWorkerOperationProgress {
        kind: "migration".to_string(),
        stage: "copying".to_string(),
        completed_bytes: 0,
        total_bytes: Some(total_bytes),
        message: Some(format!("Copying 0/{total_files} files...")),
    });

    let mut copied_records = Vec::with_capacity(total_files);
    let mut completed_bytes: u64 = 0;
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];

    for (idx, (rel_path, _file_len)) in files_to_copy.into_iter().enumerate() {
        #[cfg(test)]
        if let Some(limit) = options.fail_copy_after_files
            && idx >= limit
        {
            return Err(DesktopWorkerError::migration_failed(format!(
                "Simulated copy I/O failure at file index {idx}"
            )));
        }

        let src_path = source.join(&rel_path);
        let dst_path = target.join(&rel_path);
        let src_meta = fs::metadata(&src_path).map_err(|err| {
            DesktopWorkerError::migration_failed(format!(
                "Failed to read permissions for {}: {err}",
                src_path.display()
            ))
        })?;

        let mut src_file = fs::File::open(&src_path).map_err(|err| {
            DesktopWorkerError::migration_failed(format!(
                "Failed to open source file {}: {err}",
                src_path.display()
            ))
        })?;
        let mut dst_file = fs::File::create(&dst_path).map_err(|err| {
            DesktopWorkerError::migration_failed(format!(
                "Failed to create destination file {}: {err}",
                dst_path.display()
            ))
        })?;

        let mut hasher = Sha256::new();
        loop {
            let n = src_file.read(&mut buffer).map_err(|err| {
                DesktopWorkerError::migration_failed(format!(
                    "Failed to read source file {}: {err}",
                    src_path.display()
                ))
            })?;
            if n == 0 {
                break;
            }
            dst_file.write_all(&buffer[..n]).map_err(|err| {
                DesktopWorkerError::migration_failed(format!(
                    "Failed to write destination file {}: {err}",
                    dst_path.display()
                ))
            })?;
            hasher.update(&buffer[..n]);
            completed_bytes = completed_bytes.saturating_add(n as u64);
        }
        dst_file.flush().map_err(|err| {
            DesktopWorkerError::migration_failed(format!(
                "Failed to flush destination file {}: {err}",
                dst_path.display()
            ))
        })?;
        drop(dst_file);

        // Preserve executable bits and file permissions on destination.
        fs::set_permissions(&dst_path, src_meta.permissions()).map_err(|err| {
            DesktopWorkerError::migration_failed(format!(
                "Failed to preserve permissions for {}: {err}",
                dst_path.display()
            ))
        })?;

        let expected_sha256: [u8; 32] = hasher.finalize().into();
        copied_records.push(FileCopyRecord {
            rel_path,
            expected_sha256,
        });

        on_progress(DesktopWorkerOperationProgress {
            kind: "migration".to_string(),
            stage: "copying".to_string(),
            completed_bytes,
            total_bytes: Some(total_bytes),
            message: Some(format!("Copied {}/{total_files} files", idx + 1)),
        });
    }

    #[cfg(test)]
    if options.corrupt_target_after_copy
        && let Some(first) = copied_records.first()
    {
        let dst_path = target.join(&first.rel_path);
        let mut bytes = fs::read(&dst_path).unwrap_or_default();
        if let Some(first_byte) = bytes.first_mut() {
            *first_byte ^= 0xFF;
        } else {
            bytes.push(0xFF);
        }
        let _ = fs::write(&dst_path, bytes);
    }
    #[cfg(not(test))]
    let _ = options;

    on_progress(DesktopWorkerOperationProgress {
        kind: "migration".to_string(),
        stage: "verifying".to_string(),
        completed_bytes: total_bytes,
        total_bytes: Some(total_bytes),
        message: Some(format!(
            "Verifying SHA-256 checksums for {total_files} files..."
        )),
    });

    for record in &copied_records {
        let dst_path = target.join(&record.rel_path);
        let actual_sha256 = sha256_file(&dst_path, &mut buffer).map_err(|err| {
            DesktopWorkerError::migration_failed(format!(
                "Failed to verify destination file {}: {err}",
                dst_path.display()
            ))
        })?;
        if actual_sha256 != record.expected_sha256 {
            return Err(DesktopWorkerError::migration_failed(format!(
                "SHA-256 verification mismatch after copying {}",
                record.rel_path.display()
            )));
        }
    }

    #[cfg(unix)]
    {
        for (rel, link) in &engine_links {
            std::os::unix::fs::symlink(link, target.join(rel))
                .map_err(|err| DesktopWorkerError::migration_failed(err.to_string()))?;
        }
        for (rel, _) in engine_links {
            if !target.join(rel).is_file() {
                return Err(DesktopWorkerError::migration_failed(
                    "Broken llama.cpp library link",
                ));
            }
        }
    }
    Ok(())
}

fn sha256_file(path: &Path, buffer: &mut [u8]) -> io::Result<[u8; 32]> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    loop {
        let n = file.read(buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Cleans up partial target contents after a failed cross-FS migration or preference save.
pub(crate) fn rollback_migration_target(validated: &ValidatedMigrationTarget) {
    let target = &validated.target_path;
    if validated.target_existed_empty {
        if let Ok(entries) = fs::read_dir(target) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && !path.is_symlink() {
                    if let Err(error) = fs::remove_dir_all(&path) {
                        tracing::warn!(
                            path = %path.display(),
                            %error,
                            "failed to remove partial migration directory during rollback"
                        );
                    }
                } else if let Err(error) = fs::remove_file(&path) {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "failed to remove partial migration file during rollback"
                    );
                }
            }
        }
    } else if target.exists()
        && let Err(error) = fs::remove_dir_all(target)
    {
        tracing::warn!(
            target = %target.display(),
            %error,
            "failed to remove partial migration target during rollback"
        );
    }
}

/// Removes the old source runtime root after a verified cross-FS copy + preference save.
pub(crate) fn remove_migration_source(source: &Path) -> Result<(), DesktopWorkerError> {
    if !source.exists() {
        return Ok(());
    }
    fs::remove_dir_all(source).map_err(|err| {
        DesktopWorkerError::migration_failed(format!(
            "Migrated files were verified at the new location, but removing old runtime root {} failed: {err}",
            source.display()
        ))
    })
}

/// Deletes the selected storage scopes and reconciles `active.json` pointers.
pub(crate) fn execute_scoped_purge(
    layout: &WorkerLayout,
    scopes: &[WorkerStoragePurgeScope],
) -> Result<(), DesktopWorkerError> {
    let scope_set: HashSet<WorkerStoragePurgeScope> = scopes.iter().copied().collect();

    if scope_set.contains(&WorkerStoragePurgeScope::EngineAudio)
        || scope_set.contains(&WorkerStoragePurgeScope::EngineLlama)
        || scope_set.contains(&WorkerStoragePurgeScope::IrisBundle)
    {
        // 先撤销活动指针。账本损坏时不删任何文件，也不能留下指向已删除版本的指针。
        reconcile_components_active_json(&layout.components_active_pointer_path(), &scope_set)?;
    }
    if scope_set.contains(&WorkerStoragePurgeScope::WorkerCore) {
        remove_dir_if_exists(&layout.worker_bin_dir())?;
    }
    if scope_set.contains(&WorkerStoragePurgeScope::EngineAudio) {
        remove_dir_if_exists(&layout.engine_audio_dir())?;
    }
    if scope_set.contains(&WorkerStoragePurgeScope::EngineLlama) {
        remove_dir_if_exists(&layout.engine_llama_dir())?;
    }
    if scope_set.contains(&WorkerStoragePurgeScope::IrisBundle) {
        remove_dir_if_exists(&layout.iris_bundle_dir())?;
    }
    if scope_set.contains(&WorkerStoragePurgeScope::Models) {
        remove_dir_if_exists(&layout.models_dir())?;
    }
    if scope_set.contains(&WorkerStoragePurgeScope::WorkerState) {
        remove_dir_if_exists(layout.state_dir())?;
    }

    Ok(())
}

fn remove_dir_if_exists(path: &Path) -> Result<(), DesktopWorkerError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(path).map_err(|err| {
                    DesktopWorkerError::purge_failed(format!(
                        "Failed to remove directory {}: {err}",
                        path.display()
                    ))
                })
            } else {
                fs::remove_file(path).map_err(|err| {
                    DesktopWorkerError::purge_failed(format!(
                        "Failed to remove {}: {err}",
                        path.display()
                    ))
                })
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(DesktopWorkerError::purge_failed(format!(
            "Failed to inspect {}: {err}",
            path.display()
        ))),
    }
}

fn reconcile_components_active_json(
    pointer_path: &Path,
    scopes: &HashSet<WorkerStoragePurgeScope>,
) -> Result<(), DesktopWorkerError> {
    let bytes = match fs::read(pointer_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(DesktopWorkerError::purge_failed(format!(
                "Failed to read {}: {err}",
                pointer_path.display()
            )));
        }
    };

    let mut value = serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|err| {
        DesktopWorkerError::purge_failed(format!("Invalid components active.json: {err}"))
    })?;

    let strip_keys = |map: &mut serde_json::Map<String, serde_json::Value>| {
        if scopes.contains(&WorkerStoragePurgeScope::EngineAudio) {
            map.remove("engine-audio");
            map.remove("engine_audio");
        }
        if scopes.contains(&WorkerStoragePurgeScope::EngineLlama) {
            map.remove(stravia_worker_contract::COMPONENT_ID_ENGINE_LLAMA);
        }
        if scopes.contains(&WorkerStoragePurgeScope::IrisBundle) {
            map.remove("iris-bundle");
            map.remove("iris_bundle");
        }
    };

    let root = value
        .as_object_mut()
        .ok_or_else(|| DesktopWorkerError::purge_failed("Invalid components active.json"))?;
    if let Some(entries) = root.get_mut("components") {
        // 版本化账本必须保留 components 对象，即便最后一个组件也已移除。
        strip_keys(
            entries
                .as_object_mut()
                .ok_or_else(|| DesktopWorkerError::purge_failed("Invalid active components map"))?,
        );
    } else {
        strip_keys(root);
        if root.is_empty() {
            return fs::remove_file(pointer_path)
                .map_err(|err| DesktopWorkerError::purge_failed(err.to_string()));
        }
    }

    let parent = pointer_path.parent().unwrap_or_else(|| Path::new("."));
    let payload = serde_json::to_vec_pretty(&value).map_err(|err| {
        DesktopWorkerError::purge_failed(format!(
            "Failed to serialize {}: {err}",
            pointer_path.display()
        ))
    })?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|err| {
        DesktopWorkerError::purge_failed(format!(
            "Failed to create temp file for {}: {err}",
            pointer_path.display()
        ))
    })?;
    temp.write_all(&payload).map_err(|err| {
        DesktopWorkerError::purge_failed(format!(
            "Failed to write {}: {err}",
            pointer_path.display()
        ))
    })?;
    temp.as_file().sync_all().map_err(|err| {
        DesktopWorkerError::purge_failed(format!(
            "Failed to sync {}: {err}",
            pointer_path.display()
        ))
    })?;
    temp.persist(pointer_path).map_err(|err| {
        DesktopWorkerError::purge_failed(format!(
            "Failed to persist {}: {}",
            pointer_path.display(),
            err.error
        ))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_usage_breakdown_counts_each_tier_skips_broken_symlinks_and_handles_missing_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());

        // Missing directories all report 0.
        assert_eq!(
            compute_disk_usage_breakdown(&layout),
            DiskUsageBreakdown::default()
        );

        // Populate worker_core, engine_audio, models, worker_state (leave iris_bundle absent for CE).
        fs::create_dir_all(layout.worker_bin_dir().join("0.1.0")).expect("worker-bin");
        fs::write(
            layout.worker_bin_dir().join("0.1.0/stravia-worker"),
            vec![1u8; 100],
        )
        .expect("write core");
        fs::write(layout.active_pointer_path(), vec![2u8; 25]).expect("write active");

        fs::create_dir_all(layout.engine_audio_dir().join("v1-cpu")).expect("engine-audio");
        fs::write(
            layout.engine_audio_dir().join("v1-cpu/libaudiocpp.so"),
            vec![3u8; 250],
        )
        .expect("write audio");

        fs::create_dir_all(layout.models_dir().join("blobs/sha256/ab")).expect("models");
        fs::write(
            layout.models_dir().join("blobs/sha256/ab/model.gguf"),
            vec![4u8; 1024],
        )
        .expect("write model");

        fs::create_dir_all(layout.logs_dir()).expect("logs");
        fs::write(layout.log_file_path(), vec![5u8; 77]).expect("write log");

        // Add a broken symlink inside models — must be skipped without error.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                dir.path().join("does-not-exist"),
                layout.models_dir().join("broken-link"),
            )
            .expect("create broken symlink");
        }

        let breakdown = compute_disk_usage_breakdown(&layout);
        assert_eq!(breakdown.worker_core, 125);
        assert_eq!(breakdown.engine_audio, 250);
        assert_eq!(breakdown.iris_bundle, 0);
        assert_eq!(breakdown.models, 1024);
        assert_eq!(breakdown.worker_state, 77);
    }

    #[test]
    fn validate_migration_target_rejects_empty_self_descendant_and_non_empty_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("worker-runtime");
        fs::create_dir_all(&source).expect("create source");

        let empty_err = validate_migration_target(&source, "   ").expect_err("empty rejected");
        assert_eq!(empty_err.code, "INVALID_MIGRATION_TARGET");

        let self_err = validate_migration_target(&source, source.to_str().unwrap())
            .expect_err("self rejected");
        assert_eq!(self_err.code, "INVALID_MIGRATION_TARGET");

        let nested = source.join("nested/child");
        let nested_err = validate_migration_target(&source, nested.to_str().unwrap())
            .expect_err("descendant rejected");
        assert_eq!(nested_err.code, "INVALID_MIGRATION_TARGET");

        let non_empty = dir.path().join("non-empty");
        fs::create_dir_all(&non_empty).expect("create non_empty");
        fs::write(non_empty.join("existing.txt"), b"keep").expect("write existing");
        let non_empty_err = validate_migration_target(&source, non_empty.to_str().unwrap())
            .expect_err("non-empty rejected");
        assert_eq!(non_empty_err.code, "INVALID_MIGRATION_TARGET");

        // Valid empty existing directory succeeds.
        let empty_existing = dir.path().join("empty-target");
        fs::create_dir_all(&empty_existing).expect("create empty_existing");
        let validated = validate_migration_target(&source, empty_existing.to_str().unwrap())
            .expect("empty existing dir accepted");
        assert!(validated.target_existed_empty);
    }

    #[test]
    fn cross_fs_copy_verifies_sha256_and_rolls_back_on_corruption() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("src-runtime");
        fs::create_dir_all(source.join("models")).expect("create src");
        fs::write(source.join("models/a.bin"), b"payload-alpha-12345").expect("write a");
        fs::write(source.join("models/b.bin"), b"payload-beta-67890").expect("write b");

        // 1. Corrupt target after copy -> SHA-256 verification must fail & rollback cleans target.
        let bad_target = dir.path().join("dst-corrupt");
        let validated_bad =
            validate_migration_target(&source, bad_target.to_str().unwrap()).expect("valid");
        let err = transfer_runtime_root(
            &source,
            &validated_bad,
            &MigrationTransferOptions {
                force_cross_fs_copy: true,
                fail_copy_after_files: None,
                corrupt_target_after_copy: true,
            },
            |_| {},
        )
        .expect_err("corrupted copy must fail SHA-256 verification");
        assert_eq!(err.code, "MIGRATION_FAILED");
        assert!(err.message.contains("SHA-256"));
        rollback_migration_target(&validated_bad);
        assert!(!bad_target.exists(), "rollback must remove partial target");
        assert!(
            source.join("models/a.bin").is_file(),
            "source must remain intact"
        );

        // 2. Clean cross-FS copy -> passes SHA-256 verification and emits progress.
        let good_target = dir.path().join("dst-good");
        let validated_good =
            validate_migration_target(&source, good_target.to_str().unwrap()).expect("valid");
        let mut stages = Vec::new();
        let outcome = transfer_runtime_root(
            &source,
            &validated_good,
            &MigrationTransferOptions {
                force_cross_fs_copy: true,
                fail_copy_after_files: None,
                corrupt_target_after_copy: false,
            },
            |progress| stages.push(progress.stage),
        )
        .expect("cross-FS copy must succeed");
        assert_eq!(outcome, TransferOutcome::CopiedAndVerified);
        assert!(stages.iter().any(|s| s == "copying"));
        assert!(stages.iter().any(|s| s == "verifying"));
        assert_eq!(
            fs::read(good_target.join("models/a.bin")).expect("read a"),
            b"payload-alpha-12345"
        );
        assert_eq!(
            fs::read(good_target.join("models/b.bin")).expect("read b"),
            b"payload-beta-67890"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cross_fs_copy_keeps_llama_sonames_and_rejects_escaping_links() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let engine = Path::new("components/engine-llama/b13368-cpu");
        let src = source.join(engine);
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("libllama.so.1.2"), b"runtime").unwrap();
        symlink("libllama.so.1.2", src.join("libllama.so.1")).unwrap();
        symlink("libllama.so.1", src.join("libllama.so")).unwrap();
        let target = dir.path().join("new");
        copy_and_verify_runtime_root(
            &source,
            &target,
            &MigrationTransferOptions::default(),
            |_| {},
        )
        .unwrap();
        let link = target.join(engine).join("libllama.so");
        assert!(link.is_symlink());
        assert_eq!(fs::read(link).unwrap(), b"runtime");
        for (i, destination) in ["../external", "/external", "missing", "libggml.so"]
            .iter()
            .enumerate()
        {
            symlink(destination, src.join("libggml.so")).unwrap();
            let err = copy_and_verify_runtime_root(
                &source,
                &dir.path().join(format!("invalid-{i}")),
                &MigrationTransferOptions::default(),
                |_| {},
            )
            .unwrap_err();
            assert_eq!(err.code, "MIGRATION_FAILED");
            fs::remove_file(src.join("libggml.so")).unwrap();
        }
    }

    #[test]
    fn text_engine_purge_preserves_the_active_audio_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let layout = WorkerLayout::new(dir.path().join("runtime"), dir.path().join("state"));
        let text = layout.components_dir().join("engine-llama");
        fs::create_dir_all(&text).unwrap();
        fs::write(text.join("libllama.so"), b"text").unwrap();
        fs::create_dir_all(layout.engine_audio_dir()).unwrap();
        fs::write(layout.engine_audio_dir().join("libaudiocpp.so"), b"audio").unwrap();
        fs::write(layout.components_active_pointer_path(), br#"{"schema_version":1,"components":{"engine-llama":{"version":"text"},"engine-audio":{"version":"audio"}}}"#).unwrap();
        let scopes =
            serde_json::from_str::<Vec<WorkerStoragePurgeScope>>(r#"["engine_llama"]"#).unwrap();
        let before = serde_json::to_value(compute_disk_usage_breakdown(&layout)).unwrap();
        assert_eq!(before["engine_llama"], 4);
        execute_scoped_purge(&layout, &scopes).unwrap();
        let active: serde_json::Value =
            serde_json::from_slice(&fs::read(layout.components_active_pointer_path()).unwrap())
                .unwrap();
        assert!(active["components"].get("engine-llama").is_none());
        assert_eq!(active["components"]["engine-audio"]["version"], "audio");
        assert_eq!(compute_disk_usage_breakdown(&layout).engine_audio, 5);
        assert!(!text.exists());
    }

    #[test]
    fn text_purge_preserves_damaged_ledger_and_files_for_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let layout = WorkerLayout::new(dir.path().join("runtime"), dir.path().join("state"));
        fs::create_dir_all(layout.engine_llama_dir()).unwrap();
        fs::write(layout.components_active_pointer_path(), b"{").unwrap();
        execute_scoped_purge(&layout, &[WorkerStoragePurgeScope::EngineLlama]).unwrap_err();
        assert!(layout.engine_llama_dir().exists());
        assert_eq!(
            fs::read(layout.components_active_pointer_path()).unwrap(),
            b"{"
        );
    }
    #[test]
    fn scoped_purge_reconciles_components_active_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = WorkerLayout::new(
            dir.path().join("worker-runtime"),
            dir.path().join("worker-state"),
        );

        fs::create_dir_all(layout.engine_audio_dir().join("v1")).expect("engine-audio");
        fs::write(layout.engine_audio_dir().join("v1/lib.so"), b"audio").expect("audio");
        fs::create_dir_all(layout.iris_bundle_dir().join("v1")).expect("iris-bundle");
        fs::write(layout.iris_bundle_dir().join("v1/libcef.so"), b"iris").expect("iris");
        fs::write(
            layout.components_active_pointer_path(),
            serde_json::to_vec(&serde_json::json!({
                "engine-audio": { "version": "v1" },
                "iris-bundle": { "version": "v1" }
            }))
            .expect("json"),
        )
        .expect("write components active.json");

        // Purge only engine_audio -> iris-bundle remains in active.json.
        execute_scoped_purge(&layout, &[WorkerStoragePurgeScope::EngineAudio])
            .expect("purge engine_audio");
        assert!(!layout.engine_audio_dir().exists());
        assert!(layout.iris_bundle_dir().exists());
        let active: serde_json::Value = serde_json::from_slice(
            &fs::read(layout.components_active_pointer_path()).expect("read active.json"),
        )
        .expect("parse active.json");
        assert!(active.get("engine-audio").is_none());
        assert!(active.get("iris-bundle").is_some());

        // Purge iris_bundle -> active.json is removed because it is now empty.
        execute_scoped_purge(&layout, &[WorkerStoragePurgeScope::IrisBundle])
            .expect("purge iris_bundle");
        assert!(!layout.iris_bundle_dir().exists());
        assert!(!layout.components_active_pointer_path().exists());
    }
}
