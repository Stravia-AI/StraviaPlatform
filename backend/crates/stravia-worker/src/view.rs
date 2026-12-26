use tokio::sync::broadcast;

use crate::{WorkerCapacityChanged, WorkerEvent, WorkerRuntimeSnapshot};

/// 仅同步读取本机内存快照或订阅本机通知，可在数据库写事务内调用。
/// 实现不得等待网络、磁盘或其他外部 I/O，不得阻塞等待异步任务。
/// 快照不预留容量；收到通知后应重新读取当前状态。
pub trait WorkerRuntimeView: Send + Sync {
    fn worker_runtime_state(&self, worker_id: &str) -> Option<WorkerRuntimeSnapshot>;
    fn list_runtime_states(&self) -> Vec<WorkerRuntimeSnapshot>;
    fn subscribe_events(&self) -> broadcast::Receiver<WorkerEvent>;
    fn subscribe_capacity_changes(&self) -> broadcast::Receiver<WorkerCapacityChanged>;
}
