//! `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]` 计费预占与结算中性钩子 SPI。
//!
//! 社区版默认挂载 [`NoopBillingReservationHook`]（零 DB 访问、零运行期写入与开销）；
//! Phase 2+ 专业版真充值钱包实现可经本契约无缝对接 `ee_wallets` / `ee_wallet_holds` /
//! `ee_wallet_ledger`。

use serde::{Deserialize, Serialize};

use crate::principal::PrincipalScope;
use crate::usage::HookError;

/// 默认币种代码（对齐专业版 `ee_wallets.currency` 预设）。
pub const DEFAULT_BILLING_CURRENCY: &str = "CNY";

/// `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]` 计费预占请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillingReservationRequest {
    pub request_id: String,
    pub scope: PrincipalScope,
    pub project_id: String,
    pub estimated_cost_nanos: i64,
    pub currency: String,
}

/// `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]` 计费预占回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillingReservationReceipt {
    /// 社区版默认空串（零开销透传）；专业版映射至 `ee_wallet_holds.id`。
    pub reservation_id: String,
    pub held_nanos: i64,
}

/// `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]` 实际消费结算载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillingSettlement {
    pub actual_cost_nanos: i64,
    pub idempotency_key: String,
}

/// `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]`
/// 零 `sqlx` 的请求前后计费预占、结算与释放钩子。
#[async_trait::async_trait]
pub trait BillingReservationHook: Send + Sync {
    async fn reserve(
        &self,
        req: &BillingReservationRequest,
    ) -> Result<BillingReservationReceipt, HookError>;

    async fn settle(
        &self,
        receipt: &BillingReservationReceipt,
        settlement: &BillingSettlement,
    ) -> Result<(), HookError>;

    async fn release(
        &self,
        receipt: &BillingReservationReceipt,
        reason: &str,
    ) -> Result<(), HookError>;
}

/// Phase 1 社区版默认零开销透传实现（不触库、不写盘）。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopBillingReservationHook;

#[async_trait::async_trait]
impl BillingReservationHook for NoopBillingReservationHook {
    async fn reserve(
        &self,
        _req: &BillingReservationRequest,
    ) -> Result<BillingReservationReceipt, HookError> {
        Ok(BillingReservationReceipt {
            reservation_id: String::new(),
            held_nanos: 0,
        })
    }

    async fn settle(
        &self,
        _receipt: &BillingReservationReceipt,
        _settlement: &BillingSettlement,
    ) -> Result<(), HookError> {
        Ok(())
    }

    async fn release(
        &self,
        _receipt: &BillingReservationReceipt,
        _reason: &str,
    ) -> Result<(), HookError> {
        Ok(())
    }
}
