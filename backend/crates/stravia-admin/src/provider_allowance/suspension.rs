use super::{Allowance, AllowanceCondition, ProviderAllowanceSnapshot, ProviderAllowanceStatus};
use crate::AdminService;
use stravia_core::db::models::{AllowanceSuspensionState, ProviderCredentialVersion};

pub(super) async fn submit(
    admin: &AdminService,
    snapshot: &ProviderAllowanceSnapshot,
    expected: ProviderCredentialVersion,
    completed_at: i64,
    op: Option<&stravia_core::flight_recorder::PlatformOpHandle>,
) {
    if let Err(error) = submit_inner(admin, snapshot, expected, completed_at, op).await {
        tracing::warn!(provider_id = %snapshot.provider_id, error = ?error, "provider allowance suspension write failed");
        if let Some(op) = op {
            let mut details = std::collections::BTreeMap::new();
            details.insert("provider_id".into(), snapshot.provider_id.clone());
            details.insert("error".into(), error.to_string());
            op.record_step("allowance_suspension", "write_failed", details);
        }
    }
}

async fn submit_inner(
    admin: &AdminService,
    snapshot: &ProviderAllowanceSnapshot,
    expected: ProviderCredentialVersion,
    completed_at: i64,
    op: Option<&stravia_core::flight_recorder::PlatformOpHandle>,
) -> anyhow::Result<()> {
    let store = admin.gw.storage.providers();
    let guards = store.guarded_allowance_keys(&snapshot.provider_id).await?;
    let exhausted = snapshot
        .allowances
        .iter()
        .filter(|item| {
            guards.contains(&item.key)
                && (item.condition == Some(AllowanceCondition::Exhausted)
                    || (item.key == "credits_balance"
                        && item
                            .remaining
                            .as_ref()
                            .is_some_and(|amount| amount.value <= 0.0)))
        })
        .collect::<Vec<_>>();
    let suspended = !exhausted.is_empty();
    // 任一守护项耗尽即可暂停；只有解除暂停才要求所有守护项都有可用证据。
    if !suspended
        && guards.iter().any(|key| {
            !snapshot.allowances.iter().any(|item| {
                &item.key == key
                    && (item.kind != super::AllowanceKind::QuotaWindow
                        || item.condition.is_some()
                        || item.used_percent.is_some()
                        || item.remaining.is_some())
            })
        })
    {
        if let Some(op) = op {
            let mut details = std::collections::BTreeMap::new();
            details.insert("guarded_keys".into(), guards.join(","));
            op.record_step(
                "allowance_suspension",
                "skipped_missing_guarded_key",
                details,
            );
        }
        return Ok(());
    }
    let previous = store.allowance_suspension(&snapshot.provider_id).await?;
    let state = AllowanceSuspensionState {
        suspended,
        suspended_at: if suspended {
            previous
                .as_ref()
                .filter(|state| state.suspended)
                .and_then(|state| state.suspended_at.clone())
                .or_else(|| Some(chrono::Utc::now().to_rfc3339()))
        } else {
            None
        },
        triggered_keys: exhausted.iter().map(|item| item.key.clone()).collect(),
        earliest_reset_at: earliest_reset(&exhausted, &snapshot.allowances),
        evidence_completed_at: completed_at,
    };
    let written = store
        .write_allowance_suspension(&snapshot.provider_id, expected, &state, &guards)
        .await?;
    if written {
        admin
            .gw
            .notify_allowance_suspension_changed(&snapshot.provider_id, None);
    }
    let changed = written && previous.as_ref().is_some_and(|state| state.suspended) != suspended;
    if changed {
        tracing::info!(provider_id = %snapshot.provider_id, suspended, "provider allowance suspension changed");
    }
    if let Some(op) = op
        && (!guards.is_empty() || changed)
    {
        let mut details = std::collections::BTreeMap::new();
        details.insert("suspended".into(), suspended.to_string());
        details.insert("changed".into(), changed.to_string());
        details.insert("guarded_keys".into(), guards.join(","));
        if !state.triggered_keys.is_empty() {
            details.insert("triggered_keys".into(), state.triggered_keys.join(","));
        }
        let outcome = if suspended {
            if changed {
                "suspended"
            } else {
                "still_suspended"
            }
        } else if changed {
            "resumed"
        } else {
            "active"
        };
        op.record_step("allowance_suspension", outcome, details);
    }
    Ok(())
}

fn earliest_reset(exhausted: &[&Allowance], items: &[Allowance]) -> Option<i64> {
    exhausted
        .iter()
        .filter_map(|item| {
            item.blocked_by
                .as_ref()
                .and_then(|key| items.iter().find(|parent| &parent.key == key))
                .and_then(|parent| parent.reset_at)
                .or(item.reset_at)
        })
        .min()
}

#[test]
fn guarded_short_window_wakes_on_unguarded_parent_reset() {
    let mut items: Vec<Allowance> = serde_json::from_value(serde_json::json!([
        {"key":"5h","label":"Session","kind":"quota_window","condition":"exhausted","guarded":true,"forecast":{"status":"unknown"},"blocked_by":"weekly","reset_at":100},
        {"key":"weekly","label":"Week","kind":"quota_window","condition":"exhausted","guarded":false,"forecast":{"status":"unknown"},"reset_at":500}
    ])).unwrap();
    assert_eq!(earliest_reset(&[&items[0]], &items), Some(500));
    items[1].reset_at = None;
    assert_eq!(earliest_reset(&[&items[0]], &items), Some(100));
}

pub(super) async fn decorate(
    admin: &AdminService,
    snapshot: &mut ProviderAllowanceSnapshot,
) -> anyhow::Result<()> {
    let store = admin.gw.storage.providers();
    let guards = store.guarded_allowance_keys(&snapshot.provider_id).await?;
    apply_guards(snapshot, &guards);
    snapshot.suspension = store
        .allowance_suspension(&snapshot.provider_id)
        .await?
        .and_then(|state| state.suspension());
    snapshot.account_hold = store
        .account_hold(&snapshot.provider_id)
        .await?
        .and_then(|state| state.hold());
    Ok(())
}

pub(super) fn apply_guards(snapshot: &mut ProviderAllowanceSnapshot, guards: &[String]) {
    snapshot.missing_guarded_keys = if snapshot.status == ProviderAllowanceStatus::Error {
        Vec::new()
    } else {
        guards
            .iter()
            .filter(|key| !snapshot.allowances.iter().any(|item| &item.key == *key))
            .cloned()
            .collect()
    };
    for item in &mut snapshot.allowances {
        item.guarded = guards.contains(&item.key);
    }
    for model in &mut snapshot.models {
        for item in &mut model.allowances {
            item.guarded = false;
        }
    }
}
