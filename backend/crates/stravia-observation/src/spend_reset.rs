use anyhow::{Context, Result, ensure};
use jiff::{
    Timestamp, ToSpan,
    civil::{Date, Time},
    tz::TimeZone,
};
use serde::{Deserialize, Serialize};

/// 项目或 API Key 的消费额度清零计划。时间为 IANA 时区内的 `HH:MM`。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SpendResetPolicy {
    /// 每月第 1–31 日；短月取当月最后一天，不改变后续月份的计划日。
    Monthly {
        day: u8,
        time: String,
        timezone: String,
    },
    /// 从 `YYYY-MM-DD` 开始，每隔 1–36500 个当地自然日清零。
    IntervalDays {
        days: u32,
        first_reset_date: String,
        time: String,
        timezone: String,
    },
}

impl SpendResetPolicy {
    /// 已到期时直接跳到当前周期。以保存的到期点为下界，不回溯配置生效前的周期。
    /// 返回实际清零时间（RFC 3339 UTC）和新的到期点（Unix 秒）。
    pub fn rollover(&self, due: i64, now: i64) -> Result<(String, i64)> {
        let (last, next) = self.window(now)?;
        let reset = last.unwrap_or(due).max(due);
        Ok((Timestamp::from_second(reset)?.to_string(), next))
    }

    /// 校验计划并返回 `(最近一次清零边界, 下一次清零边界)`，输入输出均为 Unix 秒。
    /// 前者包含 `now`，首次清零前为 `None`；后者严格晚于 `now`。
    /// 计划无效或时间超出可表示范围时返回错误。
    pub fn window(&self, now: i64) -> Result<(Option<i64>, i64)> {
        let (time, timezone) = match self {
            Self::Monthly { time, timezone, .. } | Self::IntervalDays { time, timezone, .. } => {
                (time, timezone)
            }
        };
        ensure!(
            time.len() == 5 && time.as_bytes()[2] == b':',
            "spend reset time must use HH:MM"
        );
        let time: Time = time.parse().context("invalid spend reset time")?;
        let zone = TimeZone::get(timezone).context("invalid spend reset IANA timezone")?;
        ensure!(!zone.is_unknown(), "invalid spend reset IANA timezone");
        let today = zone.to_datetime(Timestamp::from_second(now)?).date();
        // Jiff 的 compatible 规则：跳时按间隙长度顺延，重复时间只取第一次。
        // 必须按实际时间戳判断边界，不能直接比较回拨后的本地钟点。
        let boundary = |date: Date| -> Result<i64> {
            Ok(zone
                .to_ambiguous_timestamp(date.to_datetime(time))
                .compatible()?
                .as_second())
        };

        match self {
            Self::Monthly { day, .. } => {
                ensure!((1..=31).contains(day), "spend reset day must be 1-31");
                let in_month = |month: Date| -> Result<i64> {
                    let day = (*day as i8).min(month.days_in_month());
                    boundary(Date::new(month.year(), month.month(), day)?)
                };
                let current = in_month(today)?;
                if current <= now {
                    Ok((Some(current), in_month(today.checked_add(1.month())?)?))
                } else {
                    Ok((Some(in_month(today.checked_sub(1.month())?)?), current))
                }
            }
            Self::IntervalDays {
                days,
                first_reset_date,
                ..
            } => {
                ensure!(
                    (1..=36500).contains(days),
                    "spend reset days must be 1-36500"
                );
                let date = first_reset_date.as_bytes();
                ensure!(
                    date.len() == 10 && date[4] == b'-' && date[7] == b'-',
                    "first_reset_date must use YYYY-MM-DD"
                );
                let first: Date = first_reset_date
                    .parse()
                    .context("invalid first_reset_date")?;
                if today < first {
                    return Ok((None, boundary(first)?));
                }
                // 直接按自然日余数定位候选日，避免从很早的锚点逐期推进。
                let days = *days as i32;
                let remainder = today.since(first)?.get_days() % days;
                let mut date = today.checked_sub(remainder.days())?;
                let mut current = boundary(date)?;
                if current <= now {
                    return Ok((Some(current), boundary(date.checked_add(days.days())?)?));
                }
                // 通常只需回退一期；跨国际日期变更线时，整天跳过可使两个边界重合。
                let next = current;
                while date > first {
                    date = date.checked_sub(days.days())?;
                    current = boundary(date)?;
                    if current <= now {
                        return Ok((Some(current), next));
                    }
                }
                Ok((None, next))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unix(value: &str) -> i64 {
        value.parse::<Timestamp>().unwrap().as_second()
    }

    fn interval(days: u32, first: &str, time: &str, timezone: &str) -> SpendResetPolicy {
        SpendResetPolicy::IntervalDays {
            days,
            first_reset_date: first.into(),
            time: time.into(),
            timezone: timezone.into(),
        }
    }

    #[test]
    fn monthly_clamps_only_the_short_month() {
        let policy = SpendResetPolicy::Monthly {
            day: 31,
            time: "00:15".into(),
            timezone: "Asia/Shanghai".into(),
        };
        let feb = unix("2024-02-28T16:15:00Z");
        assert_eq!(
            policy.window(feb - 1).unwrap(),
            (Some(unix("2024-01-30T16:15:00Z")), feb)
        );
        assert_eq!(
            policy.window(feb).unwrap(),
            (Some(feb), unix("2024-03-30T16:15:00Z"))
        );
    }

    #[test]
    fn interval_never_extends_before_first_reset() {
        let policy = interval(3, "2024-02-28", "08:00", "Asia/Shanghai");
        let first = unix("2024-02-28T00:00:00Z");
        assert_eq!(policy.window(first - 86400).unwrap(), (None, first));
        assert_eq!(policy.window(first - 1).unwrap(), (None, first));
        assert_eq!(
            policy.window(first).unwrap(),
            (Some(first), unix("2024-03-02T00:00:00Z"))
        );
        assert_eq!(
            policy.window(unix("2024-03-07T23:59:59Z")).unwrap(),
            (
                Some(unix("2024-03-05T00:00:00Z")),
                unix("2024-03-08T00:00:00Z")
            )
        );
    }

    #[test]
    fn spring_gap_shifts_only_the_missing_time() {
        let policy = interval(1, "2024-03-09", "02:30", "America/New_York");
        let shifted = unix("2024-03-10T07:30:00Z");
        assert_eq!(
            policy.window(shifted - 1).unwrap(),
            (Some(unix("2024-03-09T07:30:00Z")), shifted)
        );
        assert_eq!(
            policy.window(shifted).unwrap(),
            (Some(shifted), unix("2024-03-11T06:30:00Z"))
        );
    }

    #[test]
    fn fall_fold_resets_only_at_the_first_occurrence() {
        let policy = interval(1, "2024-11-01", "01:30", "America/New_York");
        let first = unix("2024-11-03T05:30:00Z");
        let next = unix("2024-11-04T06:30:00Z");
        for now in [first, first + 1800, first + 3600] {
            assert_eq!(policy.window(now).unwrap(), (Some(first), next));
        }
    }

    #[test]
    fn skipped_civil_day_does_not_introduce_a_future_window_start() {
        let policy = interval(1, "2011-12-29", "01:00", "Pacific/Apia");
        assert_eq!(
            policy.window(unix("2011-12-30T10:30:00Z")).unwrap(),
            (
                Some(unix("2011-12-29T11:00:00Z")),
                unix("2011-12-30T11:00:00Z")
            )
        );
    }

    #[test]
    fn rejects_invalid_calendar_fields_and_unknown_fields() {
        for day in [0, 32] {
            let policy = SpendResetPolicy::Monthly {
                day,
                time: "00:00".into(),
                timezone: "UTC".into(),
            };
            assert!(policy.window(0).is_err());
        }
        for policy in [
            interval(0, "2024-01-01", "00:00", "UTC"),
            interval(36501, "2024-01-01", "00:00", "UTC"),
            interval(1, "2023-02-29", "00:00", "UTC"),
            interval(1, "20240101", "00:00", "UTC"),
            interval(1, "2024-01-01", "9:00", "UTC"),
            interval(1, "2024-01-01", "24:00", "UTC"),
            interval(1, "2024-01-01", "00:00", "Invalid/Zone"),
            interval(1, "2024-01-01", "00:00", "Etc/Unknown"),
        ] {
            assert!(policy.window(0).is_err(), "{policy:?}");
        }
        let invalid = r#"{"type":"monthly","day":1,"time":"00:00","timezone":"UTC","days":1}"#;
        assert!(serde_json::from_str::<SpendResetPolicy>(invalid).is_err());
    }
}
