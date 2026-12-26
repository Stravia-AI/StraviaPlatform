use super::*;

// 结构化窗口只在同组比较。独立 bucket、未知分组和并列叠加权益不推断包含关系。
fn window(item: &Allowance) -> Option<(Option<String>, u64)> {
    if item.kind != AllowanceKind::QuotaWindow || item.label.ends_with(" (disabled)") {
        return None;
    }
    let group = if let Some(encoded) = item.key.strip_prefix("window:") {
        Some(serde_json::from_str::<(String, String)>(encoded).ok()?.0)
    } else if item.key.contains(':')
        || ["monthly_", "trial_", "bonus_", "extra_usage_"]
            .iter()
            .any(|prefix| item.key.starts_with(prefix))
    {
        return None;
    } else {
        None
    };
    let seconds = item
        .window_seconds
        .filter(|v| *v > 0)
        .or(match item.key.as_str() {
            "5h" => Some(18_000),
            "1d" | "daily" => Some(86_400),
            "7d" | "weekly" => Some(604_800),
            "30d" | "monthly" => Some(30 * 86_400),
            _ => None,
        })?;
    Some((group, seconds))
}

pub(super) fn map_group(
    raw: Vec<stravia_vendor_sdk::AllowanceItem>,
) -> anyhow::Result<Vec<Allowance>> {
    let mut items = raw
        .into_iter()
        .map(map_allowance)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let overflow = items.iter().any(|item| {
        item.kind == AllowanceKind::Balance
            && !item.label.ends_with(" (disabled)")
            && (item.key == "credits_unlimited"
                || (item.key == "extra_usage"
                    && item_available(item)
                    && item.remaining.as_ref().is_some_and(|r| r.value > 0.0)))
    });
    let exhausted = items
        .iter()
        .filter(|item| item.condition == Some(AllowanceCondition::Exhausted))
        .filter_map(|item| Some((window(item)?, item.reset_at, item.key.clone())))
        .collect::<Vec<_>>();
    for item in &mut items {
        let Some((pool, duration)) = window(item) else {
            continue;
        };
        if item.upstream_allowed.unwrap_or(overflow && pool.is_none()) {
            continue;
        }
        item.blocked_by = exhausted
            .iter()
            .filter(|((group, seconds), _, _)| *group == pool && *seconds > duration)
            .max_by_key(|((_, seconds), reset, _)| (*reset, *seconds))
            .map(|(_, _, key)| key.clone());
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn monthly_exhaustion_blocks_daily_and_session_windows_without_durations() {
        for keys in [
            &["daily", "monthly"][..],
            &["5h", "weekly", "monthly"],
            &["1d", "30d"],
        ] {
            let (parent, children) = keys.split_last().unwrap();
            let raw = keys
                .iter()
                .map(|key| {
                    serde_json::from_value(serde_json::json!({
                        "kind":"quota_window", "key": key, "label":key,
                        "condition":if key==parent {"exhausted"} else {"normal"}
                    }))
                    .unwrap()
                })
                .collect();
            let items = map_group(raw).unwrap();
            for item in &items[..children.len()] {
                assert_eq!(item.blocked_by.as_deref(), Some(*parent), "{}", item.key);
            }
        }
    }

    #[test]
    fn latest_exhausted_parent_wins_only_within_its_pool() {
        let item = |key: &str, seconds: u64, reset: i64, condition: &str| serde_json::json!({"key":key,"kind":"quota_window","label":key,"window_seconds":seconds,"resets_at_unix_ms":reset,"condition":condition,"used_percent":"100"});
        let items = map_group(
            serde_json::from_value(serde_json::json!([
                item("short", 1, 1, "normal"),
                item("medium", 2, 500, "exhausted"),
                item("long", 3, 300, "exhausted"),
                item("rounded", 4, 900, "tight"),
                item("window:[\"A\",\"5h\"]", 1, 1, "normal"),
                item("window:[\"B\",\"weekly\"]", 5, 1000, "exhausted"),
                item("bonus_credits", 1, 1, "normal")
            ]))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(items[0].blocked_by.as_deref(), Some("medium"));
        assert_eq!(items[2].blocked_by, None);
        assert_eq!(items[4].blocked_by, None);
        assert_eq!(items[6].blocked_by, None);
    }
}
