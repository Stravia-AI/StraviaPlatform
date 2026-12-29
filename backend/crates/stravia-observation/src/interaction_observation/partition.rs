//! 写入和索引任务共享同一实例已提交的近期路由提示。清理可能删行，
//! 所以提示仅用于第一次查找；未命中必须按原键重查，不能据此写入或删除。
use chrono::NaiveDate;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

#[derive(Default)]
struct Recent {
    days: HashMap<String, NaiveDate>,
    order: VecDeque<String>,
}

#[derive(Clone, Default)]
pub(super) struct DayHints(Arc<parking_lot::Mutex<Recent>>);

tokio::task_local!(pub(super) static HINTS: DayHints);

pub(crate) fn remember(id: &str, day: NaiveDate) {
    HINTS
        .try_with(|hints| {
            let mut recent = hints.0.lock();
            if recent.days.insert(id.to_owned(), day).is_none() {
                recent.order.push_back(id.to_owned());
                if recent.order.len() > 4096
                    && let Some(old) = recent.order.pop_front()
                {
                    recent.days.remove(&old);
                }
            }
        })
        .ok();
}

pub(crate) fn candidates(id: &str) -> impl Iterator<Item = Option<NaiveDate>> {
    candidates_with_pending(id, None)
}

pub(super) fn candidates_with_pending(
    id: &str,
    pending: Option<NaiveDate>,
) -> impl Iterator<Item = Option<NaiveDate>> {
    let hint = pending.or_else(|| {
        HINTS
            .try_with(|hints| hints.0.lock().days.get(id).copied())
            .ok()
            .flatten()
    });
    hint.into_iter().map(Some).chain(std::iter::once(None))
}
