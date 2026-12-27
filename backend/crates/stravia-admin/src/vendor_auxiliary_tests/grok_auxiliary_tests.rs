use super::*;
use crate::GatewayAdminExt;

#[tokio::test]
async fn grok_allowance_maps_plan_usage_and_spend_limit_to_supported_kinds() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::provider_allowance::{ProviderAllowanceBillingKind, ProviderAllowanceBillingPeriod};

    fn encode_varint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    fn write_varint(out: &mut Vec<u8>, field: u32, value: u64) {
        encode_varint(out, (field as u64) << 3);
        encode_varint(out, value);
    }

    fn write_f64(out: &mut Vec<u8>, field: u32, value: f64) {
        encode_varint(out, ((field as u64) << 3) | 1);
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn write_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
        encode_varint(out, ((field as u64) << 3) | 2);
        encode_varint(out, bytes.len() as u64);
        out.extend_from_slice(bytes);
    }

    // 复现真实抓取的 Free 套餐响应（仅有 total_percent_used=0.5，无 limit/spend_limit）
    // 以及 Pro 套餐含 plan_usage 金额与 spend_limit_usage 的完整响应。
    let free_usage = {
        let mut plan_usage = Vec::new();
        write_varint(&mut plan_usage, 1, 1);
        write_varint(&mut plan_usage, 3, 1);
        write_f64(&mut plan_usage, 14, 0.5);

        let mut spend_limit = Vec::new();
        write_varint(&mut spend_limit, 5, 0);

        let mut body = Vec::new();
        write_varint(&mut body, 1, 1_796_468_010_497);
        write_varint(&mut body, 2, 1_799_146_410_497);
        write_bytes(&mut body, 3, &plan_usage);
        write_bytes(&mut body, 4, &spend_limit);
        body
    };
    let free_plan_info = {
        let mut inner = Vec::new();
        write_bytes(&mut inner, 1, b"Free");
        write_bytes(&mut inner, 3, b"Free");
        write_varint(&mut inner, 4, 1_799_146_410_497);
        let mut body = Vec::new();
        write_bytes(&mut body, 1, &inner);
        body
    };

    let pro_usage = {
        let mut plan_usage = Vec::new();
        // 复现真实 Pro 套餐：基础 $20 池已用完 (remaining=0)，但赠送池仍有余额，综合已用 95.03%
        write_varint(&mut plan_usage, 1, 2500);
        write_varint(&mut plan_usage, 2, 2000);
        write_varint(&mut plan_usage, 3, 500);
        write_varint(&mut plan_usage, 4, 0);
        write_varint(&mut plan_usage, 5, 2000);
        write_f64(&mut plan_usage, 14, 95.03);

        let mut spend_limit = Vec::new();
        write_varint(&mut spend_limit, 5, 5000);
        write_varint(&mut spend_limit, 6, 1250);
        write_varint(&mut spend_limit, 7, 3750);

        let mut body = Vec::new();
        write_varint(&mut body, 1, 1_796_468_010_497);
        write_varint(&mut body, 2, 1_799_146_410_497);
        write_bytes(&mut body, 3, &plan_usage);
        write_bytes(&mut body, 4, &spend_limit);
        write_varint(&mut body, 6, 1);
        body
    };
    let pro_plan_info = {
        let mut inner = Vec::new();
        write_bytes(&mut inner, 1, b"Pro");
        write_varint(&mut inner, 2, 2000);
        write_bytes(&mut inner, 3, b"$20/mo");
        write_varint(&mut inner, 4, 1_799_146_410_497);
        write_varint(&mut inner, 6, 1); // MONTHLY
        let mut body = Vec::new();
        write_bytes(&mut body, 1, &inner);
        body
    };
    let pro_hard_limit = {
        let mut body = Vec::new();
        write_varint(&mut body, 1, 50); // $50 hard limit
        body
    };

    let weekly_reset_ms: i64 = 1_797_072_810_497;
    let pro_weekly_usage = {
        let mut plan_usage = Vec::new();
        write_varint(&mut plan_usage, 2, 2000);
        write_varint(&mut plan_usage, 4, 0);
        write_varint(&mut plan_usage, 5, 2000);
        write_f64(&mut plan_usage, 14, 99.996);

        let mut spend_limit = Vec::new();
        // 即使返回残留 individual_limit，GetHardLimit no_usage_based_allowed=true 时也不应上报 extra_usage
        write_varint(&mut spend_limit, 5, 5000);
        write_varint(&mut spend_limit, 6, 5000);
        write_varint(&mut spend_limit, 7, 0);

        let mut body = Vec::new();
        write_varint(&mut body, 1, 1_796_468_010_497);
        write_varint(&mut body, 2, 1_799_146_410_497);
        write_bytes(&mut body, 3, &plan_usage);
        write_bytes(&mut body, 4, &spend_limit);
        write_varint(&mut body, 6, 1);
        body
    };
    let pro_weekly_plan_info = {
        let mut inner = Vec::new();
        write_bytes(&mut inner, 1, b"Pro");
        write_varint(&mut inner, 2, 2000);
        write_bytes(&mut inner, 3, b"$20/mo");
        write_varint(&mut inner, 4, 1_799_146_410_497);
        write_varint(&mut inner, 6, 2); // WEEKLY
        write_varint(&mut inner, 7, weekly_reset_ms as u64);
        let mut body = Vec::new();
        write_bytes(&mut body, 1, &inner);
        body
    };
    let disabled_hard_limit = {
        let mut body = Vec::new();
        write_varint(&mut body, 1, 50);
        write_varint(&mut body, 2, 1); // no_usage_based_allowed = true
        body
    };

    let usage_calls = Arc::new(AtomicUsize::new(0));
    let plan_calls = Arc::new(AtomicUsize::new(0));
    let hard_limit_calls = Arc::new(AtomicUsize::new(0));
    let usage_calls_handler = Arc::clone(&usage_calls);
    let plan_calls_handler = Arc::clone(&plan_calls);
    let hard_limit_calls_handler = Arc::clone(&hard_limit_calls);
    let server = local_tls_server(9, move |request| match request.path.as_str() {
        "/aiserver.v1.DashboardService/GetCurrentPeriodUsage" => {
            match usage_calls_handler.fetch_add(1, Ordering::SeqCst) {
                0 => LocalResponse::protobuf(free_usage.clone()),
                1 => LocalResponse::protobuf(pro_usage.clone()),
                _ => LocalResponse::protobuf(pro_weekly_usage.clone()),
            }
        }
        "/aiserver.v1.DashboardService/GetPlanInfo" => {
            match plan_calls_handler.fetch_add(1, Ordering::SeqCst) {
                0 => LocalResponse::protobuf(free_plan_info.clone()),
                1 => LocalResponse::protobuf(pro_plan_info.clone()),
                _ => LocalResponse::protobuf(pro_weekly_plan_info.clone()),
            }
        }
        "/aiserver.v1.DashboardService/GetHardLimit" => {
            match hard_limit_calls_handler.fetch_add(1, Ordering::SeqCst) {
                0 => LocalResponse::protobuf(disabled_hard_limit.clone()),
                1 => LocalResponse::protobuf(pro_hard_limit.clone()),
                _ => LocalResponse::protobuf(disabled_hard_limit.clone()),
            }
        }
        other => panic!("unexpected Cursor dashboard request: {other}"),
    })
    .await?;

    let (_directory, gateway) = gateway_for(&server, &["xai-grok"]).await?;
    let provider = synthetic_oauth_provider(&gateway, "xai-grok", false).await?;

    let free_snapshot =
        with_real_time_limit(gateway.admin().refresh_provider_allowance(&provider.id))
            .await??
            .expect("xai-grok supports allowance");
    assert_eq!(
        free_snapshot.status,
        ProviderAllowanceStatus::Fresh,
        "unexpected error: {:?}",
        free_snapshot.error
    );
    assert_eq!(free_snapshot.error, None);
    assert_eq!(free_snapshot.plan_label.as_deref(), Some("Free"));
    assert_eq!(free_snapshot.billing, None);
    assert_eq!(free_snapshot.allowances.len(), 1);
    let free_cycle = &free_snapshot.allowances[0];
    assert_eq!(free_cycle.key, "billing_cycle");
    assert_eq!(free_cycle.kind, AllowanceKind::QuotaWindow);
    assert_eq!(free_cycle.used_percent, Some(0.5));
    assert_eq!(free_cycle.window_seconds, Some(2_678_400));
    assert_eq!(free_cycle.reset_at, Some(1_799_146_410_497));
    assert_eq!(free_cycle.condition, Some(AllowanceCondition::Normal));

    let pro_snapshot =
        with_real_time_limit(gateway.admin().refresh_provider_allowance(&provider.id))
            .await??
            .expect("xai-grok supports allowance");
    assert_eq!(
        pro_snapshot.status,
        ProviderAllowanceStatus::Fresh,
        "unexpected error: {:?}",
        pro_snapshot.error
    );
    assert_eq!(pro_snapshot.error, None);
    assert_eq!(pro_snapshot.plan_label.as_deref(), Some("Pro"));
    let billing = pro_snapshot.billing.expect("Pro subscription billing");
    assert_eq!(billing.kind, ProviderAllowanceBillingKind::Subscription);
    assert_eq!(billing.period, Some(ProviderAllowanceBillingPeriod::Month));
    let price = billing.price.expect("Pro price");
    assert_eq!(price.amount, "20");
    assert_eq!(price.currency, "USD");
    assert_eq!(pro_snapshot.allowances.len(), 2);

    let pro_monthly = pro_snapshot
        .allowances
        .iter()
        .find(|item| item.key == "monthly")
        .expect("monthly item");
    assert_eq!(pro_monthly.kind, AllowanceKind::QuotaWindow);
    assert!(pro_monthly.used.is_none());
    assert!(pro_monthly.remaining.is_none());
    assert!(pro_monthly.limit.is_none());
    assert_eq!(pro_monthly.used_percent, Some(95.03));
    assert_eq!(pro_monthly.window_seconds, Some(2_678_400));
    assert_eq!(pro_monthly.condition, Some(AllowanceCondition::Tight));

    let extra = pro_snapshot
        .allowances
        .iter()
        .find(|item| item.key == "extra_usage")
        .expect("extra_usage item");
    assert_eq!(extra.kind, AllowanceKind::Balance);
    assert_eq!(extra.used.as_ref().map(|a| a.value), Some(12.5));
    assert_eq!(extra.remaining.as_ref().map(|a| a.value), Some(37.5));
    assert_eq!(extra.limit.as_ref().map(|a| a.value), Some(50.0));
    assert_eq!(extra.used_percent, Some(25.0));
    assert_eq!(extra.condition, Some(AllowanceCondition::Normal));

    let weekly_snapshot =
        with_real_time_limit(gateway.admin().refresh_provider_allowance(&provider.id))
            .await??
            .expect("xai-grok supports allowance");
    assert_eq!(weekly_snapshot.status, ProviderAllowanceStatus::Fresh);
    assert_eq!(weekly_snapshot.allowances.len(), 1);
    let pro_weekly = &weekly_snapshot.allowances[0];
    assert_eq!(pro_weekly.key, "weekly");
    assert_eq!(pro_weekly.kind, AllowanceKind::QuotaWindow);
    assert!(pro_weekly.remaining.is_none());
    assert_eq!(pro_weekly.used_percent, Some(99.996));
    assert_eq!(pro_weekly.window_seconds, Some(7 * 24 * 60 * 60));
    assert_eq!(pro_weekly.reset_at, Some(weekly_reset_ms));
    assert_eq!(pro_weekly.condition, Some(AllowanceCondition::Tight));

    gateway.shutdown().await;
    server.task.await??;
    Ok(())
}
