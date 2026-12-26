//! 供应商可用性只读投影与额度事件扩展点。只暴露路由事实，不传递凭据或原始额度响应。
use crate::{db::ExtensionTx, domain_view::ViewError, usage::HookError};
use chrono::{DateTime, Utc};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suspension {
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    pub triggered_keys: Arc<[String]>,
    pub earliest_reset_at: Option<DateTime<Utc>>,
}

impl Suspension {
    pub fn contains(&self, at: DateTime<Utc>) -> bool {
        self.start <= at && self.end.is_none_or(|end| at < end)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelAvailability {
    /// 别名消歧后的规范 ID。
    pub model_id: String,
    pub enabled: bool,
    pub suspension: Option<Suspension>,
}

/// 一次读取在同一快照上求值。两层 suspension 仅包含求值时已生效的暂停窗口，
/// 不包含历史或未来窗口。额度采集退避不等同于禁止路由。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAvailability {
    pub enabled: bool,
    pub credential_invalid: bool,
    pub account_held: bool,
    pub hold_reason: Option<Arc<str>>,
    pub guarded_allowance_keys: Arc<[String]>,
    pub suspension: Option<Suspension>,
    pub refresh_backoff_until: Option<DateTime<Utc>>,
    pub model: Option<ModelAvailability>,
}

impl ProviderAvailability {
    pub fn available(&self) -> bool {
        self.enabled
            && !self.credential_invalid
            && !self.account_held
            && self.suspension.is_none()
            && self
                .model
                .as_ref()
                .is_none_or(|model| model.enabled && model.suspension.is_none())
    }
}

#[async_trait::async_trait]
pub trait CeProviderAvailabilityView: Send + Sync {
    /// 未找到指定供应商或指定模型时返回 None。只读内存快照，不发起 I/O。
    fn availability(
        &self,
        provider_id: &str,
        model_id: Option<&str>,
    ) -> Result<Option<ProviderAvailability>, ViewError>;

    /// 在调用方事务中读取，包括该事务尚未提交的变更，不读缓存。
    async fn availability_in_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        provider_id: &str,
        model_id: Option<&str>,
    ) -> Result<Option<ProviderAvailability>, ViewError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllowanceEvent<'a> {
    pub occurred_at: DateTime<Utc>,
    pub provider_id: &'a str,
    pub account_identity: &'a str,
    pub kind: AllowanceEventKind<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllowanceEventKind<'a> {
    StateChanged {
        model_id: Option<&'a str>,
        item_key: &'a str,
        state: &'a str,
    },
    /// 触发键与重置时间随暂停窗口传递。
    Suspended {
        model_id: Option<&'a str>,
        window: &'a Suspension,
    },
    Resumed {
        model_id: Option<&'a str>,
    },
    ResetSettled {
        request_id: &'a str,
        succeeded: bool,
    },
}

/// 事务内由调用方传播错误并决定回滚；提交后通知不持有事务。
#[async_trait::async_trait]
pub trait AllowanceEventHook: Send + Sync {
    async fn on_event_in_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        event: AllowanceEvent<'_>,
    ) -> Result<(), HookError>;
    async fn on_event(&self, event: AllowanceEvent<'_>) -> Result<(), HookError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAllowanceEventHook;

#[async_trait::async_trait]
impl AllowanceEventHook for NoopAllowanceEventHook {
    async fn on_event_in_tx(
        &self,
        _: &mut dyn ExtensionTx,
        _: AllowanceEvent<'_>,
    ) -> Result<(), HookError> {
        Ok(())
    }
    async fn on_event(&self, _: AllowanceEvent<'_>) -> Result<(), HookError> {
        Ok(())
    }
}
