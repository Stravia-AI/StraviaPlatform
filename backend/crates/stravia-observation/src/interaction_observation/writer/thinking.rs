//! 思考项可以早于请求结束很多轮。实时镜像只展示；收尾批独立保留可恢复的规范项，
//! 不占用持久游标，不在读取屏障、轮次结束或工具调用时提前落盘。
use super::{HashMap, LiveContentBlock, ObservationUpdate, RunEvent, TextBuffer, event_bytes};

// 按正文、外壳和事件的逻辑字节计，不把小项目的容器开销当作零。
const RUN_BYTES: usize = 32 * 1024 * 1024;
const TOTAL_BYTES: usize = 128 * 1024 * 1024;
const RUN_ITEMS: usize = 1024;
const TOTAL_ITEMS: usize = 8192;

#[derive(Default)]
pub(super) struct Thinking {
    runs: HashMap<String, Items>,
    bytes: usize,
    count: usize,
}

#[derive(Default)]
pub(super) struct Items {
    pub(super) events: Vec<(RunEvent, Option<String>, i64)>,
    pub(super) received: Vec<(i64, u64)>,
    bytes: usize,
    revisions: Vec<u64>,
}

impl Thinking {
    pub(super) fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.runs.retain(|run, items| {
            if keep(run) {
                return true;
            }
            self.bytes -= items.bytes;
            self.count -= items.events.len();
            false
        });
    }

    fn take(&mut self, run: &str) -> Option<Items> {
        let items = self.runs.remove(run)?;
        self.bytes -= items.bytes;
        self.count -= items.events.len();
        Some(items)
    }
}

impl TextBuffer {
    /// 仅容量不足时返回 false；实时通道超限不丢弃规范正文。
    pub(super) fn stage_thinking(
        &mut self,
        interaction: &str,
        run: &str,
        mut event: RunEvent,
        at: i64,
        order: u64,
    ) -> bool {
        // 读取时 parts 由规范 item 的 envelope 与正文重建，不保留第二份 JSON。
        if let RunEvent::ModelThinking { parts, .. } = &mut event {
            drop(std::mem::take(parts));
        }
        let RunEvent::ModelThinking {
            model_turn_id,
            attempt_id,
            text,
            block_id,
            ..
        } = &event
        else {
            unreachable!("canonical thinking item");
        };
        let mut received = (at, order);
        let mut revision = 1;
        if let Some(preview) = self.blocks.remove(block_id) {
            self.retained_bytes -= preview.allocated_bytes;
            received = (preview.at, preview.receive_order.unwrap_or(order));
            revision = preview.revision + 1;
        }
        let pending = &mut self.thinking;
        let current = pending.runs.get(run);
        // block_id 由 attempt 和 item 序号构成。修订沿用首次到达顺序，不拼接重复终稿。
        let existing = current.and_then(|items| {
            items.events.iter().position(|(old, _, _)| {
            matches!(old, RunEvent::ModelThinking { block_id: id, .. } if id == block_id)
        })
        });
        let previous = existing.map_or(0, |i| event_bytes(&current.unwrap().events[i].0));
        let bytes = event_bytes(&event);
        let run_size = current.map_or(0, |items| items.bytes) - previous + bytes;
        let total = pending.bytes - previous + bytes;
        if run_size > RUN_BYTES
            || total > TOTAL_BYTES
            || (existing.is_none()
                && (pending.count >= TOTAL_ITEMS
                    || current.is_some_and(|items| items.events.len() >= RUN_ITEMS)))
        {
            self.live.remove(block_id);
            return false;
        }
        let items = pending.runs.entry(run.to_owned()).or_default();
        if let Some(i) = existing {
            received = items.received[i];
            revision = items.revisions[i] + 1;
        }
        if self.live.replace(LiveContentBlock {
            block_id: block_id.clone(),
            interaction_id: interaction.into(),
            run_id: run.into(),
            kind: "model_thinking_delta".into(),
            model_turn_id: Some(model_turn_id.clone()),
            attempt_id: Some(attempt_id.clone()),
            occurred_at: received.0,
            receive_order: Some(received.1),
            revision,
            text: text.clone(),
        }) {
            self.live.publish(block_id);
        } else {
            self.live.remove(block_id);
            self.live.emit(ObservationUpdate::LiveGap {
                interaction_id: interaction.into(),
                run_id: run.into(),
                reason: "live_capacity".into(),
            });
        }
        items.bytes = run_size;
        pending.bytes = total;
        if let Some(i) = existing {
            items.events[i].0 = event;
            items.revisions[i] = revision;
        } else {
            pending.count += 1;
            items.events.push((event, None, at));
            items.received.push(received);
            items.revisions.push(revision);
        }
        true
    }

    pub(super) fn take_thinking(&mut self, run: &str) -> Option<Items> {
        let items = self.thinking.take(run)?;
        for (event, _, _) in &items.events {
            if let RunEvent::ModelThinking { block_id, .. } = event
                && super::BATCH_POST_COMMIT
                    .try_with(|post| post.borrow_mut().retired_thinking.push(block_id.clone()))
                    .is_err()
            {
                self.live.remove(block_id);
            }
        }
        Some(items)
    }
}
