use stravia_vendor_sdk::AllowanceItem;

/// Derives the Guest condition from reported usage before falling back to amounts.
pub fn condition(item: &AllowanceItem) -> Option<String> {
    let used_percent = item
        .used_percent
        .as_ref()
        .and_then(|raw| raw.parse::<f64>().ok());
    let remaining = item
        .remaining
        .as_ref()
        .and_then(|amount| amount.value.parse::<f64>().ok());

    if let Some(used) = used_percent
        && used.is_finite()
        && used >= 100.0
    {
        return Some("exhausted".to_owned());
    }
    if let Some(remaining) = remaining
        && remaining.is_finite()
        && remaining <= 0.0
    {
        return Some("exhausted".to_owned());
    }

    let remaining_percent = match used_percent {
        Some(used) if used.is_finite() => 100.0 - used,
        _ => {
            let limit = item.limit.as_ref()?.value.parse::<f64>().ok()?;
            let remaining = remaining?;
            if !limit.is_finite() || !remaining.is_finite() || limit <= 0.0 {
                return None;
            }
            remaining / limit * 100.0
        }
    };
    let label = if remaining_percent < 20.0 {
        "tight"
    } else {
        "normal"
    };
    Some(label.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_vendor_sdk::AllowanceAmount;

    #[test]
    fn derives_guest_condition() {
        let cases = [
            (None, None, None, None),
            (Some("100"), Some("invalid"), Some("0"), Some("exhausted")),
            (Some("99.99"), None, None, Some("tight")),
            (Some("80"), None, None, Some("normal")),
            (Some("80.01"), None, None, Some("tight")),
            (Some("0"), None, None, Some("normal")),
            (Some("80"), Some("invalid"), Some("invalid"), Some("normal")),
            (Some("0"), Some("0"), None, Some("exhausted")),
            (Some("0"), Some("-1"), None, Some("exhausted")),
            (None, Some("0"), Some("0"), Some("exhausted")),
            (None, Some("-1"), Some("-1"), Some("exhausted")),
            (Some("invalid"), Some("20"), Some("100"), Some("normal")),
            (Some("NaN"), Some("19"), Some("100"), Some("tight")),
            (Some("inf"), Some("20"), Some("100"), Some("normal")),
            (Some("-inf"), Some("20"), Some("100"), Some("normal")),
            (Some("-1e308"), None, None, Some("normal")),
            (None, Some("1"), Some("0"), None),
            (None, Some("1"), Some("-1"), None),
            (None, Some("inf"), Some("100"), None),
            (None, Some("1"), Some("inf"), None),
            (None, Some("NaN"), Some("100"), None),
            (None, Some("1"), Some("NaN"), None),
            (None, Some("invalid"), Some("100"), None),
            (None, Some("1"), Some("invalid"), None),
            (None, Some("1e308"), Some("1e-308"), Some("normal")),
            (None, Some("1e-308"), Some("1e308"), Some("tight")),
        ];
        for (used, remaining, limit, expected) in cases {
            let amount = |value: Option<&str>| {
                value.map(|value| AllowanceAmount {
                    value: value.to_owned(),
                    unit: "requests".to_owned(),
                    currency: None,
                })
            };
            let item = AllowanceItem {
                key: "window".to_owned(),
                label: "Window".to_owned(),
                kind: "quota_window".to_owned(),
                used: None,
                remaining: amount(remaining),
                limit: amount(limit),
                used_percent: used.map(str::to_owned),
                window_seconds: None,
                upstream_allowed: None,
                resets_at_unix_ms: None,
                condition: None,
            };
            assert_eq!(
                condition(&item).as_deref(),
                expected,
                "{used:?} {remaining:?} {limit:?}"
            );
        }
    }
}
