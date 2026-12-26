//! 供应商可用性只读投影与额度事件扩展点。只暴露路由事实，不传递凭据或原始额度响应。
use crate::domain_view::ViewError;
use chrono::{DateTime, Utc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Suspension {
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
}

impl Suspension {
    pub fn contains(self, at: DateTime<Utc>) -> bool {
        self.start <= at && self.end.is_none_or(|end| at < end)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelAvailability {
    pub enabled: bool,
    pub suspension: Option<Suspension>,
}

/// 一次读取在同一快照上求值。额度采集退避不等同于禁止路由。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderAvailability {
    pub enabled: bool,
    pub credential_invalid: bool,
    pub account_held: bool,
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
                .is_none_or(|model| model.enabled && model.suspension.is_none())
    }
}

pub trait CeProviderAvailabilityView: Send + Sync {
    /// 未找到指定供应商或指定模型时返回 None。只读内存快照，不发起 I/O。
    fn availability(
        &self,
        provider_id: &str,
        model_id: Option<&str>,
    ) -> Result<Option<ProviderAvailability>, ViewError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllowanceEvent<'a> {
    StateChanged {
        provider_id: &'a str,
        model_id: Option<&'a str>,
        item_key: &'a str,
        state: &'a str,
    },
    Suspended {
        provider_id: &'a str,
        model_id: Option<&'a str>,
        window: Suspension,
    },
    Resumed {
        provider_id: &'a str,
        model_id: Option<&'a str>,
    },
    ResetSettled {
        provider_id: &'a str,
        request_id: &'a str,
        succeeded: bool,
    },
}

/// 提交后的事件通知契约，不参与路由判定或事务提交。
pub trait AllowanceEventHook: Send + Sync {
    fn on_event(&self, event: AllowanceEvent<'_>);
}

#[derive(Default, Clone, Copy)]
pub struct NoopAllowanceEventHook;

impl AllowanceEventHook for NoopAllowanceEventHook {
    #[inline]
    fn on_event(&self, _: AllowanceEvent<'_>) {}
}
