//! 独立业务请求的本地滚动窗口。准入不依赖日志、Token 计量、RPM 或联网状态。
mod delivery;
mod store;
pub mod store_pg18;
#[cfg(test)]
mod tests;

use crate::Gateway;
pub use delivery::{HttpSurface, deliver_http};
use std::sync::Arc;
use store::WindowStore;

const WINDOW_MS: i64 = 86_400_000;
const LIMIT: u64 = 10_000;
const DEFAULT_FREE_WINDOW_MODE: FreeWindowMode = FreeWindowMode::CountOnly;
const MODE_ENV: &str = "STRAVIA_INSTANCE_WINDOW_MODE";

pub(crate) use stravia_runtime_contract::usage::FreeWindowMode;

impl crate::config::GatewayConfig {
    /// 首次设置时尚未创建 Gateway，宿主可在进入设置流程前拒绝非法配置。
    pub fn validate_instance_window_mode(&self) -> anyhow::Result<()> {
        self.instance_window_mode().map(|_| ())
    }

    pub(crate) fn instance_window_mode(&self) -> anyhow::Result<FreeWindowMode> {
        let value = std::env::var_os(MODE_ENV);
        #[cfg(any(test, feature = "test-support"))]
        let value = self
            .test_instance_window_mode
            .map(std::ffi::OsString::from)
            .or(value);
        match value.as_deref() {
            None => Ok(DEFAULT_FREE_WINDOW_MODE),
            Some(value) if value == "enforce" => Ok(FreeWindowMode::Enforce),
            Some(value) if value == "count-only" => Ok(FreeWindowMode::CountOnly),
            Some(_) => anyhow::bail!("{MODE_ENV} must be enforce or count-only"),
        }
    }
}

/// 本地管理快照 v1。不限时仅报告总数，上限、剩余和恢复时间均为 null。
/// 非空有限窗口报告最早退出时间；已满时报告足以恢复一个名额的时刻（UTC Unix 毫秒）。
#[derive(Debug, serde::Serialize)]
pub struct WindowStatus {
    pub version: u8,
    pub window_seconds: i64,
    pub total: i64,
    pub limit: Option<i64>,
    pub available: Option<i64>,
    pub earliest_release_at_ms: Option<i64>,
}

/// 用尽是 429；无法可靠准入时拒绝派发，不回退到内存计数。
#[derive(Debug, Copy, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WindowError {
    #[error("Instance request limit reached. Earliest release: {at_ms} (Unix ms).")]
    Exhausted { at_ms: i64, retry_after: u64 },
    #[error("Instance request quota unavailable. Check the system clock.")]
    Clock,
    #[error("Instance request quota unavailable.")]
    Unavailable,
}

impl WindowError {
    const EXHAUSTED: (&str, http::StatusCode) = (
        "instance_window_exhausted",
        http::StatusCode::TOO_MANY_REQUESTS,
    );
    const CLOCK: (&str, http::StatusCode) = (
        "instance_clock_anomaly",
        http::StatusCode::SERVICE_UNAVAILABLE,
    );
    const UNAVAILABLE: (&str, http::StatusCode) = (
        "instance_window_unavailable",
        http::StatusCode::SERVICE_UNAVAILABLE,
    );

    fn rejection(self) -> (&'static str, http::StatusCode) {
        match self {
            Self::Exhausted { .. } => Self::EXHAUSTED,
            Self::Clock => Self::CLOCK,
            Self::Unavailable => Self::UNAVAILABLE,
        }
    }

    /// 跨协议稳定的恢复提示码，不泄露授权或存储信息。
    pub fn code(self) -> &'static str {
        self.rejection().0
    }

    // 嵌入式工具只携带稳定错误码，不能靠传输层任务上下文才能得到正确状态。
    pub(crate) fn status_for_code(code: &str) -> Option<http::StatusCode> {
        [Self::EXHAUSTED, Self::CLOCK, Self::UNAVAILABLE]
            .into_iter()
            .find_map(|(name, status)| (code == name).then_some(status))
    }

    pub(crate) fn status(self) -> u16 {
        self.rejection().1.as_u16()
    }
}

impl From<sqlx::Error> for WindowError {
    fn from(error: sqlx::Error) -> Self {
        tracing::warn!(%error, "instance request ledger unavailable");
        Self::Unavailable
    }
}

/// 同一个推理根跨模型轮次共享一次正式准入。保留原始拒绝以便入口按协议投影，
/// 不让 ModelTurnError 兼任窗口回执，也不从上游错误码推测本地拒绝。
pub(crate) struct InferenceAdmission {
    rpm: parking_lot::Mutex<Option<crate::admission::RootReservation>>,
    window: Arc<Window>,
    result: tokio::sync::OnceCell<Result<(), WindowError>>,
}

impl InferenceAdmission {
    pub(crate) fn new(window: Arc<Window>, rpm: crate::admission::RootReservation) -> Arc<Self> {
        Arc::new(Self {
            rpm: parking_lot::Mutex::new(Some(rpm)),
            window,
            result: tokio::sync::OnceCell::new(),
        })
    }

    pub(crate) async fn admit(&self) -> Result<(), WindowError> {
        *self
            .result
            .get_or_init(|| async {
                let result = self.window.admit().await;
                if let Some(rpm) = self.rpm.lock().take()
                    && result.is_ok()
                {
                    rpm.commit();
                }
                result
            })
            .await
    }

    /// 最终模型在正式受理前被拒绝。已受理的后续轮次没有可退款的预留。
    pub(crate) fn reject_before_dispatch(&self) {
        drop(self.rpm.lock().take());
    }

    pub(crate) fn rejection(&self) -> Option<WindowError> {
        self.result.get().copied().and_then(Result::err)
    }
}

// 进入 Hook 后取消或被 Hook 拒绝仍按既有入口 RPM 语义计次。
impl Drop for InferenceAdmission {
    fn drop(&mut self) {
        if let Some(rpm) = self.rpm.get_mut().take() {
            rpm.commit();
        }
    }
}

/// 已取得实例锁的窗口写事务。只能借用当前连接，不能提交、回滚或另开连接。
pub enum WindowPolicyTx<'a> {
    Sqlite(&'a mut sqlx::WriteTransaction<sqlx::Sqlite>),
    Postgres(&'a mut sqlx::postgres::PgTransaction<'static>),
}

/// 在锁内取样后调用一次；参数是已校验的数据库 Unix 毫秒，返回 true 表示应用上限。
/// 必须只读本次固定的快照，不得做 I/O 或另取时钟。
pub type PinnedWindowPolicy = Box<dyn FnOnce(i64) -> bool + Send>;

/// 可选的实例策略源，装配后优先于路由的同步策略。
#[async_trait::async_trait]
pub trait WindowPolicyProvider: Send + Sync {
    /// 在实例上锁后、取时钟前固定本次策略；失败直接回滚，不回退到同步策略。
    /// 只能返回 Clock 或 Unavailable 错误；Exhausted 由账本独占，误返回时按 Unavailable 处理。
    async fn pin_policy_tx(
        &self,
        tx: WindowPolicyTx<'_>,
        instance_id: &str,
    ) -> Result<PinnedWindowPolicy, WindowError>;
}

type Policy = dyn Fn(&str, i64) -> bool + Send + Sync;

pub(crate) struct Window {
    store: Arc<WindowStore>,
    policy: Box<Policy>,
}

impl Window {
    pub(crate) fn new(
        instance: Arc<str>,
        sqlite: Option<sqlx::SqlitePool>,
        postgres: Option<sqlx::PgPool>,
        mode: FreeWindowMode,
    ) -> Self {
        if mode == FreeWindowMode::CountOnly {
            tracing::warn!(
                "Instance requests are counted but the free 24-hour limit is not enforced. Set {MODE_ENV}=enforce and restart to enforce it."
            );
        }
        Self {
            store: Arc::new(WindowStore::new(instance, sqlite, postgres, mode)),
            policy: Box::new(|_, _| true),
        }
    }
}

impl Gateway {
    /// 宿主装配时注入本地策略。每次准入或读取额度在实例锁内调用一次，参数为实例 ID 和
    /// 已校验的账本 Unix 毫秒；回调不能做 I/O 或另取墙钟。返回 false 表示不限，仍计数。
    /// 只影响本句柄及之后从它克隆的消费者，不能覆盖已装配的路由；共享原实例账本。
    /// 若实例已安装 [`WindowPolicyProvider`]，优先使用其事务内策略，不调用此回调。
    pub fn set_instance_window_policy(
        &mut self,
        policy: impl Fn(&str, i64) -> bool + Send + Sync + 'static,
    ) {
        self.instance_window = Arc::new(Window {
            store: self.instance_window.store.clone(),
            policy: Box::new(policy),
        });
    }

    /// 仅供已授权的实例管理面。读失败或时钟异常时不返回猜测的余量。
    pub async fn instance_window_status(&self) -> Result<WindowStatus, WindowError> {
        self.instance_window.status().await
    }
}
