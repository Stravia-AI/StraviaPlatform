//! 写入和索引任务共享同一实例已提交的近期路由提示。清理可能删行，
//! 所以提示仅用于第一次查找；未命中必须按原键重查，不能据此写入或删除。
use chrono::NaiveDate;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

#[derive(Default)]
struct Recent<K> {
    days: HashMap<K, NaiveDate>,
    order: VecDeque<K>,
}

impl<K: Clone + Eq + std::hash::Hash> Recent<K> {
    fn remember(&mut self, key: K, day: NaiveDate) {
        if self.days.insert(key.clone(), day).is_none() {
            self.order.push_back(key);
            if self.order.len() > 4096
                && let Some(old) = self.order.pop_front()
            {
                self.days.remove(&old);
            }
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct DayHints {
    interactions: Arc<parking_lot::Mutex<Recent<String>>>,
    generations: Arc<parking_lot::Mutex<Recent<(String, String)>>>,
}

tokio::task_local!(pub(super) static HINTS: DayHints);

pub(crate) fn remember(id: &str, day: NaiveDate) {
    HINTS
        .try_with(|hints| hints.interactions.lock().remember(id.to_owned(), day))
        .ok();
}

pub(super) fn remember_generation(key: (String, String), day: NaiveDate) {
    HINTS
        .try_with(|hints| hints.generations.lock().remember(key, day))
        .ok();
}

pub(super) fn generation_day(key: &(String, String)) -> Option<NaiveDate> {
    HINTS
        .try_with(|hints| hints.generations.lock().days.get(key).copied())
        .ok()
        .flatten()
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
            .try_with(|hints| hints.interactions.lock().days.get(id).copied())
            .ok()
            .flatten()
    });
    hint.into_iter().map(Some).chain(std::iter::once(None))
}
