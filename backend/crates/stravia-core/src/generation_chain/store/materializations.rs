use super::{MaterializedGeneration, TurnNodeId};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use tokio::sync::OnceCell;

type Key = (String, TurnNodeId);
type Registry = Arc<Mutex<HashMap<Key, Weak<Flight>>>>;

#[derive(Default, Clone)]
pub(super) struct Materializations(Registry);

pub(super) struct Flight {
    registry: Registry,
    key: Key,
    pub(super) value: OnceCell<Arc<MaterializedGeneration>>,
}

impl Materializations {
    pub(super) fn join(&self, principal: &str, id: &TurnNodeId) -> Arc<Flight> {
        let key = (principal.to_owned(), id.clone());
        let mut registry = self.0.lock();
        if let Some(existing) = registry.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        let flight = Arc::new(Flight {
            registry: self.0.clone(),
            key: key.clone(),
            value: OnceCell::new(),
        });
        registry.insert(key, Arc::downgrade(&flight));
        flight
    }
}

// OnceCell 在初始化取消、panic 或失败时交棒。最后一个参与者离开时只清理本轮，
// 不删除在等待注册表锁期间已经开始的新一轮加载。
impl Drop for Flight {
    fn drop(&mut self) {
        let mut registry = self.registry.lock();
        if registry
            .get(&self.key)
            .is_some_and(|slot| std::ptr::eq(slot.as_ptr(), self))
        {
            registry.remove(&self.key);
        }
    }
}
