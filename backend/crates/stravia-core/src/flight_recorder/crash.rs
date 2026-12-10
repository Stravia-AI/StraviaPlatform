//! 进程 Panic 遗言捕获与启动扫描：
//! - 崩溃时原子写入脱敏后的崩溃记录至 `<diagnostics>/observation-debug/crashes/`
//! - 下次启动扫描 `crashes/` 目录，自动归入 `PlatformOp(domain = "process_crash")` 固化列表并清理已导入文件。

use std::cell::RefCell;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Once};

use serde::{Deserialize, Serialize};

use super::checkpoints::{ErrorCause, RuntimeSnapshot};
use super::redaction::scrub_diagnostic_text;

pub(crate) const CRASHES_SUBDIR: &str = "crashes";
const MAX_BACKTRACE_LINES: usize = 32;

/// 当前线程正在执行的活跃诊断上下文，供 Panic Hook 无锁读取。
#[derive(Debug, Clone, Default)]
struct ActiveThreadOp {
    run_id: Option<String>,
    op_id: Option<String>,
}

thread_local! {
    static ACTIVE_THREAD_OP: RefCell<Vec<ActiveThreadOp>> = const { RefCell::new(Vec::new()) };
}

/// RAII 作用域守卫：标记当前线程正在处理的 `run_id` / `op_id`。
pub(crate) struct ActiveOpGuard;

impl ActiveOpGuard {
    pub(crate) fn enter(run_id: Option<String>, op_id: Option<String>) -> Self {
        ACTIVE_THREAD_OP.with(|stack| {
            stack.borrow_mut().push(ActiveThreadOp { run_id, op_id });
        });
        Self
    }
}

impl Drop for ActiveOpGuard {
    fn drop(&mut self) {
        ACTIVE_THREAD_OP.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

fn current_thread_op() -> ActiveThreadOp {
    ACTIVE_THREAD_OP
        .try_with(|stack| stack.borrow().last().cloned().unwrap_or_default())
        .unwrap_or_default()
}

/// 原子写入磁盘的进程崩溃遗言记录（已脱敏）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CrashRecord {
    pub schema_version: u32,
    pub crash_id: String,
    pub occurred_at: i64,
    pub stravia_version: String,
    pub os: String,
    pub arch: String,
    pub location: Option<String>,
    pub message: String,
    pub backtrace_summary: Vec<String>,
    pub active_run_id: Option<String>,
    pub active_op_id: Option<String>,
}

impl CrashRecord {
    /// 构造经脱敏后的崩溃遗言（纯边界，测试可直接调用而无需真正终止进程）。
    pub(crate) fn build(
        occurred_at: i64,
        location: Option<String>,
        raw_message: &str,
        raw_backtrace: &str,
        active_run_id: Option<String>,
        active_op_id: Option<String>,
    ) -> Self {
        let backtrace_summary = raw_backtrace
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(MAX_BACKTRACE_LINES)
            .map(scrub_diagnostic_text)
            .collect();
        Self {
            schema_version: 1,
            crash_id: stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::CRSH,
            ),
            occurred_at,
            stravia_version: env!("CARGO_PKG_VERSION").to_owned(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            location: location.map(|loc| scrub_diagnostic_text(&loc)),
            message: scrub_diagnostic_text(raw_message),
            backtrace_summary,
            active_run_id,
            active_op_id,
        }
    }

    pub(crate) fn to_error_cause(&self) -> ErrorCause {
        ErrorCause {
            layer: "process".to_owned(),
            component: self
                .location
                .clone()
                .unwrap_or_else(|| "panic_hook".to_owned()),
            plugin_id: None,
            plugin_digest: None,
            code: "process_panic".to_owned(),
            kind: "process_crash".to_owned(),
            retryable: false,
            http_status: None,
            upstream_code: None,
            message: self.message.clone(),
        }
    }

    pub(crate) fn to_runtime_snapshot(&self) -> RuntimeSnapshot {
        RuntimeSnapshot {
            stravia_version: self.stravia_version.clone(),
            os: self.os.clone(),
            arch: self.arch.clone(),
            provider_id: None,
            vendor_id: None,
            plugin_id: None,
            plugin_digest: None,
            route_summary: None,
        }
    }
}

/// 原子写入单条崩溃遗言文件至 `crashes_dir`（临时文件 + flush + sync + rename）。
pub(crate) fn write_crash_record(crashes_dir: &Path, record: &CrashRecord) -> io::Result<PathBuf> {
    fs::create_dir_all(crashes_dir)?;
    let filename = format!("crash-{}-{}.json", record.occurred_at, record.crash_id);
    let tmp = crashes_dir.join(format!(".{filename}.tmp"));
    let final_path = crashes_dir.join(&filename);
    let bytes = serde_json::to_vec_pretty(record)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    file.write_all(&bytes)?;
    file.flush()?;
    if let Err(error) = file.sync_all() {
        tracing::warn!(%error, path = %tmp.display(), "failed to fsync crash record file");
    }
    drop(file);
    fs::rename(&tmp, &final_path)?;
    Ok(final_path)
}

/// 读取并消耗 `crashes_dir` 中所有待处理的崩溃遗言文件。
pub(crate) fn drain_pending_crashes(crashes_dir: &Path) -> Vec<CrashRecord> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(crashes_dir) else {
        return out;
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("crash-") && name.ends_with(".json") {
            paths.push(entry.path());
        } else if name.starts_with(".crash-")
            && name.ends_with(".tmp")
            && let Err(error) = fs::remove_file(entry.path())
        {
            tracing::debug!(%error, "failed to remove stale crash temp file");
        }
    }
    paths.sort();
    for path in paths {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        match serde_json::from_slice::<CrashRecord>(&bytes) {
            Ok(record) => {
                out.push(record);
                if let Err(error) = fs::remove_file(&path) {
                    tracing::warn!(%error, path = %path.display(), "failed to remove ingested crash record");
                }
            }
            Err(_) => {
                tracing::warn!("Skipping unreadable crash record file");
                if let Err(error) = fs::remove_file(&path) {
                    tracing::warn!(%error, path = %path.display(), "failed to remove unreadable crash record");
                }
            }
        }
    }
    out
}

static CRASH_DIR_SLOT: LazyLock<Arc<parking_lot::RwLock<Option<PathBuf>>>> =
    LazyLock::new(|| Arc::new(parking_lot::RwLock::new(None)));
static HOOK_INSTALLED: Once = Once::new();

/// 注册进程级 Panic Hook（与既有 Hook 串联，不会覆盖桌面端早期诊断 Hook）。
/// 重复调用只更新崩溃写入目录，不重复嵌套 Hook。
pub fn install_panic_hook(crashes_dir: PathBuf) {
    let slot = &*CRASH_DIR_SLOT;
    *slot.write() = Some(crashes_dir);
    HOOK_INSTALLED.call_once(|| {
        let slot = Arc::clone(slot);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Some(dir) = slot.read().clone() {
                let location = info
                    .location()
                    .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()));
                let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
                    (*s).to_owned()
                } else if let Some(s) = info.payload().downcast_ref::<String>() {
                    s.clone()
                } else {
                    "panic with non-string payload".to_owned()
                };
                let backtrace = std::backtrace::Backtrace::force_capture().to_string();
                let ctx = current_thread_op();
                let record = CrashRecord::build(
                    chrono::Utc::now().timestamp_millis(),
                    location,
                    &message,
                    &backtrace,
                    ctx.run_id,
                    ctx.op_id,
                );
                let _ = write_crash_record(&dir, &record);
            }
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_record_redacts_secrets_and_round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let crashes_dir = dir.path().join(CRASHES_SUBDIR);
        let record = CrashRecord::build(
            1_700_000_000_000,
            Some("src/router.rs:42:9".into()),
            "unexpected token Bearer super-secret-jwt-token while parsing",
            "0: stravia_core::router::select\n1: Bearer another-secret\n",
            Some("run-123".into()),
            Some("op-456".into()),
        );
        assert!(!record.message.contains("super-secret-jwt-token"));
        assert!(
            record
                .backtrace_summary
                .iter()
                .all(|l| !l.contains("another-secret"))
        );

        let path = write_crash_record(&crashes_dir, &record).unwrap();
        assert!(path.is_file());

        let drained = drain_pending_crashes(&crashes_dir);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0], record);
        assert!(drain_pending_crashes(&crashes_dir).is_empty());
    }
}
