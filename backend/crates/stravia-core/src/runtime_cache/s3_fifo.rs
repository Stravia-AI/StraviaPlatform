//! 类内 S3-FIFO。Ledger 串行修改链接；命中只更新当前条目的共享计数器。

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering::Relaxed},
    },
};

use super::KIB;

const MAX_USES: u8 = 3;

#[derive(Default)]
pub(super) struct Uses(AtomicU8);

impl Uses {
    pub(super) fn hit(&self) {
        self.0
            .try_update(Relaxed, Relaxed, |n| (n < MAX_USES).then_some(n + 1))
            .ok();
    }

    fn second_chance(&self) -> bool {
        self.0
            .try_update(Relaxed, Relaxed, |n| n.checked_sub(1))
            .is_ok()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Queue {
    Small,
    Main,
}

#[derive(Default)]
struct List {
    head: Option<usize>,
    tail: Option<usize>,
    weight_bytes: u64,
    len: usize,
}

struct Node {
    hash: u64,
    weight_bytes: u64,
    uses: Arc<Uses>,
    queue: Queue,
    prev: Option<usize>,
    next: Option<usize>,
}

pub(super) struct S3Fifo {
    slots: HashMap<u64, usize>,
    nodes: Vec<Node>,
    free: Vec<usize>,
    small: List,
    main: List,
    small_limit: u64,
    // 仅保存最近从 small 淘汰的不同哈希；命中期间直接进 main，不刷新历史顺序。
    ghost: VecDeque<(u64, u64)>,
    recent: HashSet<u64>,
    ghost_bytes: u64,
    ghost_limit: u64,
}

impl S3Fifo {
    pub(super) fn new(capacity_bytes: usize) -> Self {
        let small_limit = capacity_bytes / 10;
        Self {
            slots: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            small: List::default(),
            main: List::default(),
            small_limit: small_limit as u64,
            ghost: VecDeque::new(),
            recent: HashSet::new(),
            ghost_bytes: 0,
            // 以 main 的字节目标限制历史窗口，避免大条目的历史挤满按最小权重估算的队列。
            ghost_limit: (capacity_bytes - small_limit).min(65_536 * KIB) as u64,
        }
    }

    fn list(&mut self, queue: Queue) -> &mut List {
        match queue {
            Queue::Small => &mut self.small,
            Queue::Main => &mut self.main,
        }
    }

    fn unlink(&mut self, slot: usize) {
        let Node {
            prev,
            next,
            queue,
            weight_bytes,
            ..
        } = self.nodes[slot];
        if let Some(prev) = prev {
            self.nodes[prev].next = next;
        } else {
            self.list(queue).head = next;
        }
        if let Some(next) = next {
            self.nodes[next].prev = prev;
        } else {
            self.list(queue).tail = prev;
        }
        let list = self.list(queue);
        list.weight_bytes -= weight_bytes;
        list.len -= 1;
    }

    fn append(&mut self, slot: usize, queue: Queue) {
        let tail = self.list(queue).tail;
        if let Some(tail) = tail {
            self.nodes[tail].next = Some(slot);
        } else {
            self.list(queue).head = Some(slot);
        }
        let node = &mut self.nodes[slot];
        node.prev = tail;
        node.next = None;
        node.queue = queue;
        let weight = node.weight_bytes;
        let list = self.list(queue);
        list.tail = Some(slot);
        list.weight_bytes += weight;
        list.len += 1;
    }

    pub(super) fn put(&mut self, hash: u64, weight_bytes: u64) -> Arc<Uses> {
        if let Some(&slot) = self.slots.get(&hash) {
            // 同键刷新原地改权重，保留 FIFO 位置与热度。
            let node = &mut self.nodes[slot];
            let old = std::mem::replace(&mut node.weight_bytes, weight_bytes);
            let queue = node.queue;
            let list = self.list(queue);
            list.weight_bytes = list.weight_bytes - old + weight_bytes;
            // 与原队列一致，同键刷新也算一次使用，但无需重新排队。
            self.nodes[slot].uses.hit();
            return self.nodes[slot].uses.clone();
        }
        let queue = if self.recent.contains(&hash) {
            Queue::Main
        } else {
            Queue::Small
        };
        let node = Node {
            hash,
            weight_bytes,
            uses: Arc::default(),
            queue,
            prev: None,
            next: None,
        };
        let slot = if let Some(slot) = self.free.pop() {
            self.nodes[slot] = node;
            slot
        } else {
            self.nodes.push(node);
            self.nodes.len() - 1
        };
        self.slots.insert(hash, slot);
        self.append(slot, queue);
        self.nodes[slot].uses.clone()
    }

    pub(super) fn remove(&mut self, hash: u64) {
        if let Some(slot) = self.slots.remove(&hash) {
            self.unlink(slot);
            self.free.push(slot);
        }
    }

    fn evict_small(&mut self) -> Option<u64> {
        while let Some(slot) = self.small.head {
            let node = &self.nodes[slot];
            if node.uses.0.load(Relaxed) > 1 {
                self.unlink(slot);
                self.append(slot, Queue::Main);
                continue;
            }
            let hash = node.hash;
            let weight = node.weight_bytes;
            if weight <= self.ghost_limit && self.recent.insert(hash) {
                while self.ghost_bytes > self.ghost_limit - weight {
                    let (old, bytes) = self.ghost.pop_front().unwrap();
                    self.recent.remove(&old);
                    self.ghost_bytes -= bytes;
                }
                self.ghost.push_back((hash, weight));
                self.ghost_bytes += weight;
            }
            self.remove(hash);
            return Some(hash);
        }
        None
    }

    fn evict_main(&mut self) -> Option<u64> {
        // 读者可以并发补充热度；最多转三圈，避免持续命中阻塞跨类回收。
        let rotations = self.main.len * usize::from(MAX_USES);
        for turn in 0..=rotations {
            let slot = self.main.head?;
            let node = &self.nodes[slot];
            if turn == rotations || !node.uses.second_chance() {
                let hash = node.hash;
                self.remove(hash);
                return Some(hash);
            }
            self.unlink(slot);
            self.append(slot, Queue::Main);
        }
        unreachable!()
    }

    pub(super) fn evict_one(&mut self) -> Option<u64> {
        if self.small.weight_bytes > self.small_limit
            && let Some(hash) = self.evict_small()
        {
            return Some(hash);
        }
        // small 全热时会全部晋升，即使原先 main 为空也必须再尝试一次。
        self.evict_main()
            .or_else(|| self.evict_small())
            .or_else(|| self.evict_main())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn churn_reuses_slots_without_stale_links_and_bounds_ghosts() {
        let mut fifo = S3Fifo::new(10 * KIB);
        let weight = KIB as u64;
        for i in 0..10_000 {
            fifo.put(i, weight);
            fifo.put(i, weight * 2);
            fifo.remove(i);
            fifo.put(i, weight);
            assert_eq!(fifo.evict_one(), Some(i));
        }
        assert_eq!(fifo.nodes.len(), 1);
        assert_eq!(fifo.ghost.len(), 9);
        assert_eq!(fifo.recent.len(), 9);
        for i in [0, 9999, 1, 9998, 2, 9997] {
            fifo.put(i, weight);
        }
        fifo.remove(1);
        fifo.remove(9998);
        let mut count = 0;
        for (queue, list) in [(Queue::Small, &fifo.small), (Queue::Main, &fifo.main)] {
            let mut cursor = list.head;
            let mut prev = None;
            while let Some(slot) = cursor {
                let node = &fifo.nodes[slot];
                assert_eq!(node.queue, queue);
                assert_eq!(node.prev, prev);
                assert_eq!(fifo.slots[&node.hash], slot);
                prev = cursor;
                cursor = node.next;
                count += 1;
                assert!(count <= fifo.slots.len());
            }
            assert_eq!(prev, list.tail);
            assert_eq!(list.len, 2);
            assert_eq!(list.weight_bytes, weight * 2);
        }
        assert_eq!(count, fifo.slots.len());
        assert_eq!(count + fifo.free.len(), fifo.nodes.len());
    }
}
