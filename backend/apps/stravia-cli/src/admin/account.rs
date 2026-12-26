//! 只约束内置账号操作，不推断宿主扩展的成功回执。
use super::*;
pub(super) const IMAGE_LIMIT: usize = (10_usize * 1024 * 1024).div_ceil(3) * 4 + 64 * 1024;
pub(super) fn personal(method: &Method, route: &str) -> bool {
    matches!(
        (method.as_str(), route),
        (
            "GET" | "PUT",
            "user-quota/rpm" | "user-quota/spend" | "account/preferences"
        ) | ("POST", "user-quota/spend/reset")
            | ("GET", "account/preferences/background")
    )
}
pub(super) fn builtin(method: &Method, route: &str) -> bool {
    personal(method, route)
        || matches!(
            (method.as_str(), route),
            ("GET" | "PUT", "currency") | ("POST", "spend/preview")
        )
}
fn only(value: &Value, keys: &[&str]) -> bool {
    value.as_object().is_some_and(|fields| {
        fields
            .iter()
            .all(|(k, v)| keys.contains(&k.as_str()) || (k == "error" && v.is_null()))
    })
}
fn valid(route: &str, write: bool, data: &Value) -> bool {
    let text = |value: &Value| value.as_str().is_some_and(|s| !s.trim().is_empty());
    let optional = |value: Option<&Value>| value.is_some_and(|v| v.is_null() || text(v));
    match route {
        "currency" => {
            only(data, &["custom"])
                && data.get("custom").is_some_and(|v| {
                    (!write && v.is_null())
                        || only(v, &["symbol", "usd_rate", "first_rate", "configured_at"])
                            && ["symbol", "usd_rate", "first_rate", "configured_at"]
                                .iter()
                                .all(|k| text(&v[*k]))
                })
        }
        "account/preferences" if write => only(data, &["ok"]) && data["ok"] == true,
        "account/preferences" => {
            only(
                data,
                &[
                    "owner",
                    "theme",
                    "palette",
                    "background",
                    "locale",
                    "number_scale",
                    "experimental",
                    "custom",
                ],
            ) && text(&data["owner"])
                && ["theme", "palette", "background", "locale", "number_scale"]
                    .iter()
                    .all(|k| optional(data.get(*k)))
                && data
                    .get("experimental")
                    .is_some_and(|v| v.is_null() || v.is_boolean())
                && data.get("custom").is_some_and(|v| {
                    v.is_null()
                        || (only(v, &["revision", "name", "position", "highlight"])
                            && text(&v["revision"])
                            && v["name"].is_string()
                            && v["position"].is_i64()
                            && v["highlight"].is_u64())
                })
        }
        "account/preferences/background" => {
            data.is_null()
                || only(data, &["owner", "revision", "mime", "data"])
                    && ["owner", "revision", "mime", "data"]
                        .iter()
                        .all(|k| text(&data[*k]))
        }
        "user-quota/rpm" => {
            only(data, &["rpm_limit"])
                && data.get("rpm_limit").is_some_and(|v| {
                    v.is_null()
                        || v.as_i64()
                            .is_some_and(|n| (1..=i32::MAX as i64).contains(&n))
                })
        }
        "spend/preview" => only(data, &["next_reset_at"]) && text(&data["next_reset_at"]),
        "user-quota/spend" | "user-quota/spend/reset" => {
            let spend = &data["spend"];
            only(
                data,
                &[
                    "user_id",
                    "can_manage",
                    "spend_limit",
                    "spend_available",
                    "spend",
                    "spend_reset_policy",
                ],
            ) && only(spend, &["spent", "next_reset_at", "reset_at"])
                && text(&data["user_id"])
                && data["can_manage"].is_boolean()
                && optional(data.get("spend_limit"))
                && optional(data.get("spend_available"))
                && text(&spend["spent"])
                && optional(spend.get("next_reset_at"))
                && optional(spend.get("reset_at"))
                && (!route.ends_with("/reset") || text(&spend["reset_at"]))
                && data.get("spend_reset_policy").is_some_and(|p| {
                    p.is_null()
                        || (text(&p["time"])
                            && text(&p["timezone"])
                            && match p["type"].as_str() {
                                Some("monthly") => {
                                    only(p, &["type", "time", "timezone", "day"])
                                        && matches!(p["day"].as_u64(), Some(1..=31))
                                }
                                Some("interval_days") => {
                                    only(
                                        p,
                                        &["type", "time", "timezone", "days", "first_reset_date"],
                                    ) && matches!(p["days"].as_u64(), Some(1..=36500))
                                        && text(&p["first_reset_date"])
                                }
                                _ => false,
                            })
                })
        }
        _ => false,
    }
}
pub(super) fn receipt(route: &str, write: bool, mut result: Value) -> Result<Value> {
    if let Some(error) = task_error(&result) {
        return Err(task_failure(error, write));
    }
    for layer in [&result, &result["data"]] {
        if !layer["commit_state"].is_null() {
            return Err(task_failure(layer, write));
        }
    }
    if route == "account/preferences" && write {
        return if result.get("data").is_none() && valid(route, write, &result) {
            Ok(result)
        } else {
            Err(unknown(write))
        };
    }
    if !only(&result, &["data"]) {
        return Err(unknown(write));
    }
    let Some(data) = result.get_mut("data") else {
        return Err(unknown(write));
    };
    if !valid(route, write, data) {
        return Err(unknown(write));
    }
    if route == "account/preferences/background" && !data.is_null() {
        data["data"] = json!("[redacted]");
    }
    Ok(data.take())
}
// 不打印任意输入字段（包括图片、嵌套错误、空值键名）。额度确认只保留数值和计划类型。
pub(super) fn preview(route: &str, value: &mut Value) {
    if !route.starts_with("user-quota/") {
        *value = json!("[redacted]");
        return;
    }
    if let Some(obj) = value.as_object_mut() {
        obj.retain(|key, v| match key.as_str() {
            "rpm_limit" => v.is_null() || v.is_i64(),
            "spend_limit" => {
                v.is_null()
                    || v.as_str()
                        .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
            }
            "spend_reset_policy" => {
                if v.is_null() {
                    return true;
                }
                if matches!(v["type"].as_str(), Some("monthly" | "interval_days")) {
                    *v = json!({"type":v["type"]});
                    true
                } else {
                    false
                }
            }
            _ => false,
        });
    } else {
        *value = json!("[redacted]");
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_account_receipts() {
        for route in [
            "user-quota/rpm",
            "account/preferences",
            "currency",
            "spend/preview",
        ] {
            assert!(!builtin(&Method::PATCH, route));
            assert!(!personal(&Method::PATCH, route));
        }
        assert!(
            receipt(
                "account/preferences",
                true,
                json!({"ok":true,"image":"x".repeat(1024*1024)})
            )
            .is_err()
        );
        for v in [
            json!({}),
            json!({"data":{}}),
            json!({"data":{"rpm_limit":1},"TaskError":{}}),
            json!([{"TaskError":{}}]),
            json!({"data":{"rpm_limit":1,"extra":[{"code":"failed","message":"private"}]}}),
            json!({"data":{"rpm_limit":1,"extra":true}}),
            json!({"code":"BAD","message":"x"}),
            json!({"data":{"rpm_limit":1,"commit_state":"none"}}),
        ] {
            assert!(receipt("user-quota/rpm", true, v).is_err());
        }
        assert_eq!(
            receipt(
                "user-quota/rpm",
                true,
                json!({"data":{"rpm_limit":null},"error":null})
            )
            .unwrap(),
            json!({"rpm_limit":null})
        );
    }
}
