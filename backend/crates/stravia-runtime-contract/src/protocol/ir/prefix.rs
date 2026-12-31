//! 单次规范前缀视图（[`CanonicalPrefixView`]）。
//!
//! 为同一不可变 `Arc<AiRequest>` 快照提供按需懒计算的规范摘要视图，复用
//! [`super::canonical`] 的既有算法，供 `GenerationChain`、`RouteAffinityStore`、
//! `VendorRejectionCache` 与后续诊断检查点共享，避免热路径重复遍历和哈希漂移。
//!
//! 失效不变式：[`CanonicalPrefixView`] 内部持有原 `Arc<AiRequest>` 强引用；只要上游
//! 持有同一快照，任何通过 `Arc::make_mut` 执行的改写（Request Hook、
//! `stamp_previous_response_id`、`item_reference` 解析、`response_artifact` 回填、
//! 脱敏或媒体归一化）都会产生新的 `Arc` 分配，从而使 [`CanonicalPrefixView::matches_request`]
//! 返回 `false`，调用方通过 [`CanonicalPrefixView::for_request`] 或
//! [`CanonicalPrefixView::refresh_if_stale`] 自动重建视图，绝不读取过期摘要。

use std::fmt;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use super::{AiRequest, Role, canonical};

/// 两个规范前缀序列之间首个分叉点的位置摘要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefixDivergence {
    /// 首个分叉的 canonical history unit 下标（等于 `longest_common_units`）。
    pub unit_index: usize,
    /// 对应的 `AiItem` 下标；若一个序列是另一个的完整前缀，则为较短序列的 `items.len()`。
    pub item_index: usize,
    /// 分叉点是否落在前导 `system` / `developer` 控制区间内。
    pub in_leading_controls: bool,
}

struct ItemIndex {
    item_hashes: Arc<[[u8; 32]]>,
    /// 长度为 `request.items.len() + 1`；第 `i` 条消息对应 `unit_offsets[i]..unit_offsets[i + 1]`。
    unit_offsets: Arc<[usize]>,
}

struct CanonicalPrefixViewInner {
    request: Arc<AiRequest>,
    leading_control_items: usize,
    leading_control_units: OnceLock<usize>,
    has_compaction_trigger: OnceLock<bool>,
    total_units: OnceLock<usize>,
    controls_hash: OnceLock<[u8; 32]>,
    history_controls_hash: OnceLock<[u8; 32]>,
    item_index: OnceLock<ItemIndex>,
    history_prefixes: OnceLock<Vec<([u8; 32], usize)>>,
    retry_hash: OnceLock<[u8; 32]>,
}

/// 绑定到单个不可变 `Arc<AiRequest>` 快照的共享只读规范前缀视图。
///
/// 所有重量级字段（`controls_hash`、`history_controls_hash`、`leading_control_units`、
/// `item_hashes`、`unit_offsets`、`history_prefixes` 与 `retry_hash`）均按需计算；克隆仅递增 `Arc` 引用计数。
#[derive(Clone)]
pub struct CanonicalPrefixView {
    inner: Arc<CanonicalPrefixViewInner>,
}

impl fmt::Debug for CanonicalPrefixView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanonicalPrefixView")
            .field("item_count", &self.inner.request.items.len())
            .field("leading_control_items", &self.inner.leading_control_items)
            .field(
                "controls_hash_ready",
                &self.inner.controls_hash.get().is_some(),
            )
            .field(
                "history_controls_hash_ready",
                &self.inner.history_controls_hash.get().is_some(),
            )
            .field("item_index_ready", &self.inner.item_index.get().is_some())
            .finish()
    }
}

impl CanonicalPrefixView {
    /// 为给定的不可变请求快照构造视图；此时不计算任何哈希。
    pub fn new(request: Arc<AiRequest>) -> Self {
        let leading_control_items = request
            .items
            .iter()
            .take_while(|item| matches!(item.role, Role::System | Role::Developer))
            .count();
        Self {
            inner: Arc::new(CanonicalPrefixViewInner {
                request,
                leading_control_items,
                leading_control_units: OnceLock::new(),
                has_compaction_trigger: OnceLock::new(),
                total_units: OnceLock::new(),
                controls_hash: OnceLock::new(),
                history_controls_hash: OnceLock::new(),
                item_index: OnceLock::new(),
                history_prefixes: OnceLock::new(),
                retry_hash: OnceLock::new(),
            }),
        }
    }

    /// 由值所有权构造视图（常用于测试或非 `Arc` 调用方）。
    pub fn from_request(request: AiRequest) -> Self {
        Self::new(Arc::new(request))
    }

    /// 若已有视图仍绑定到同一 `Arc<AiRequest>` 快照则直接复用，否则按最新快照重建。
    pub fn for_request(existing: Option<&Self>, request: &Arc<AiRequest>) -> Self {
        match existing {
            Some(view) if view.matches_request(request) => view.clone(),
            _ => Self::new(Arc::clone(request)),
        }
    }

    /// 检查当前视图是否仍对应给定的 `Arc<AiRequest>` 快照。
    ///
    /// 因为视图自身持有原快照强引用，任意 `Arc::make_mut` 改写都会产生不同指针地址，
    /// 使本方法返回 `false`。
    #[inline]
    pub fn matches_request(&self, request: &Arc<AiRequest>) -> bool {
        Arc::ptr_eq(&self.inner.request, request)
    }

    /// 借用调用方同样必须指向视图持有的快照，不能按请求 ID 复用。
    pub fn matches(&self, request: &AiRequest) -> bool {
        std::ptr::eq(self.request().as_ref(), request)
    }

    pub fn has_compaction_trigger(&self) -> bool {
        *self.inner.has_compaction_trigger.get_or_init(|| {
            self.request()
                .items
                .iter()
                .any(|item| item.is_compaction_trigger())
        })
    }

    /// 当 `request` 发生改写时刷新为新视图，否则零拷贝克隆当前视图。
    pub fn refresh_if_stale(&self, request: &Arc<AiRequest>) -> Self {
        if self.matches_request(request) {
            self.clone()
        } else {
            Self::new(Arc::clone(request))
        }
    }

    /// 视图绑定的不可变请求快照。
    #[inline]
    pub fn request(&self) -> &Arc<AiRequest> {
        &self.inner.request
    }

    /// 请求中原始 `AiItem` 数量。
    #[inline]
    pub fn item_count(&self) -> usize {
        self.inner.request.items.len()
    }

    /// 前导连续 `system` / `developer` 消息条目数。
    #[inline]
    pub fn leading_control_items(&self) -> usize {
        self.inner.leading_control_items
    }

    /// 前导连续 `system` / `developer` 消息展开后的 canonical history unit 数。
    pub fn leading_control_units(&self) -> usize {
        if let Some(units) = self.inner.leading_control_units.get() {
            return *units;
        }
        if let Some(index) = self.inner.item_index.get() {
            let units = index.unit_offsets[self.inner.leading_control_items];
            let _ = self.inner.leading_control_units.set(units);
            return units;
        }
        *self.inner.leading_control_units.get_or_init(|| {
            canonical::history_unit_count(
                &self.inner.request.items[..self.inner.leading_control_items],
            )
        })
    }

    /// 缓存路由控制指纹，等价于 [`canonical::cache_controls_hash`]。
    pub fn controls_hash(&self) -> [u8; 32] {
        *self
            .inner
            .controls_hash
            .get_or_init(|| canonical::cache_controls_hash(&self.inner.request))
    }

    /// 历史/拒绝指纹控制摘要，等价于 [`canonical::history_request_controls_hash`]。
    pub fn history_controls_hash(&self) -> [u8; 32] {
        *self
            .inner
            .history_controls_hash
            .get_or_init(|| canonical::history_request_controls_hash(&self.inner.request))
    }

    /// 以原始条目边界索引滚动摘要与累计单元数，含空前缀。仅在当前不可变快照内共享。
    pub fn history_prefixes(&self) -> &[([u8; 32], usize)] {
        self.inner.history_prefixes.get_or_init(|| {
            let mut prefixes = Vec::with_capacity(self.item_count() + 1);
            let (mut digest, mut units) = canonical::history_context_hash_with_count(&[]);
            prefixes.push((digest, units));
            for item in &self.inner.request.items {
                let (next, count) =
                    canonical::append_history_context_hash_with_count(&digest, item);
                digest = next;
                units += count;
                prefixes.push((digest, units));
            }
            let _ = self.inner.total_units.set(units);
            let _ = self
                .inner
                .leading_control_units
                .set(prefixes[self.leading_control_items()].1);
            prefixes
        })
    }

    /// 仅复用已建立的前缀；相等性回退比为未使用的执行快照算整窗摘要便宜。
    pub fn cached_history_hash(&self, items: &[super::AiItem]) -> Option<[u8; 32]> {
        if !std::ptr::eq(items, self.request().items.as_slice()) {
            return None;
        }
        self.inner
            .history_prefixes
            .get()?
            .last()
            .map(|entry| entry.0)
    }

    /// 重试身份覆盖整棵请求树，不能从只含模型可见信息的历史摘要推导。
    /// 缓存成功的根摘要即可跳过所有子树；不跨请求或按客户端父 ID 查找。
    pub fn retry_request_hash(&self) -> Result<[u8; 32], serde_json::Error> {
        if let Some(hash) = self.inner.retry_hash.get() {
            return Ok(*hash);
        }
        let hash = canonical::retry_request_hash(self.request())?;
        Ok(*self.inner.retry_hash.get_or_init(|| hash))
    }

    fn item_index(&self) -> &ItemIndex {
        self.inner.item_index.get_or_init(|| {
            let (hashes, offsets) =
                canonical::item_hashes_and_unit_offsets(&self.inner.request.items);
            let leading_units = offsets[self.inner.leading_control_items];
            let _ = self.inner.leading_control_units.set(leading_units);
            let _ = self.inner.total_units.set(hashes.len());
            ItemIndex {
                item_hashes: Arc::from(hashes),
                unit_offsets: Arc::from(offsets),
            }
        })
    }

    /// 逐 canonical history unit 摘要切片，等价于 [`canonical::item_hashes`]。
    pub fn item_hashes(&self) -> &[[u8; 32]] {
        &self.item_index().item_hashes
    }

    /// 共享所有权的 unit 摘要数组句柄。
    pub fn item_hashes_arc(&self) -> Arc<[[u8; 32]]> {
        Arc::clone(&self.item_index().item_hashes)
    }

    /// 每个 `AiItem` 对应的 canonical unit 起始偏移（长度为 `item_count() + 1`）。
    pub fn unit_offsets(&self) -> &[usize] {
        &self.item_index().unit_offsets
    }

    /// 共享所有权的 unit 偏移数组句柄。
    pub fn unit_offsets_arc(&self) -> Arc<[usize]> {
        Arc::clone(&self.item_index().unit_offsets)
    }

    /// 展开后的 canonical history unit 总数（不触发全量哈希计算）。
    pub fn total_units(&self) -> usize {
        if let Some(units) = self.inner.total_units.get() {
            return *units;
        }
        if let Some(index) = self.inner.item_index.get() {
            let units = index.item_hashes.len();
            let _ = self.inner.total_units.set(units);
            return units;
        }
        *self
            .inner
            .total_units
            .get_or_init(|| canonical::history_unit_count(&self.inner.request.items))
    }

    /// 第 `item_index` 个 `AiItem` 在 `item_hashes()` 中占据的 unit 范围。
    pub fn item_unit_range(&self, item_index: usize) -> Option<Range<usize>> {
        if item_index < self.item_count() {
            let offsets = self.unit_offsets();
            Some(offsets[item_index]..offsets[item_index + 1])
        } else {
            None
        }
    }

    /// 将 canonical unit 下标映射回所属 `AiItem` 下标；若 `unit_index >= total_units()`
    /// 则返回 `item_count()`。
    pub fn item_index_for_unit(&self, unit_index: usize) -> usize {
        let offsets = self.unit_offsets();
        offsets
            .partition_point(|&offset| offset <= unit_index)
            .saturating_sub(1)
            .min(self.item_count())
    }

    /// 与另一组 canonical unit 摘要的最长公共前缀长度（以 unit 计）。
    pub fn longest_common_units(&self, other_hashes: &[[u8; 32]]) -> usize {
        self.item_hashes()
            .iter()
            .zip(other_hashes)
            .take_while(|(left, right)| left == right)
            .count()
    }

    /// 与另一 [`CanonicalPrefixView`] 的最长公共前缀长度（以 unit 计）。
    pub fn longest_common_units_with(&self, other: &Self) -> usize {
        self.longest_common_units(other.item_hashes())
    }

    /// 返回与另一组 canonical unit 摘要之间的首个分叉位置；完全一致时返回 `None`。
    pub fn first_divergence_item(&self, other_hashes: &[[u8; 32]]) -> Option<PrefixDivergence> {
        let self_hashes = self.item_hashes();
        let common = self_hashes
            .iter()
            .zip(other_hashes)
            .take_while(|(left, right)| left == right)
            .count();
        if common == self_hashes.len() && common == other_hashes.len() {
            return None;
        }
        Some(PrefixDivergence {
            unit_index: common,
            item_index: self.item_index_for_unit(common),
            in_leading_controls: common < self.leading_control_units(),
        })
    }

    /// 返回与另一 [`CanonicalPrefixView`] 之间的首个分叉位置；完全一致时返回 `None`。
    pub fn first_divergence_with(&self, other: &Self) -> Option<PrefixDivergence> {
        self.first_divergence_item(other.item_hashes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ir::{
        AiItem, ContentBlock, Continuation, MediaSource, MessageContent, ToolCall,
    };

    fn message(role: Role, text: &str) -> AiItem {
        AiItem {
            role,
            content: MessageContent::Text(Arc::new(text.to_owned())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    #[test]
    fn matches_canonical_functions_across_multi_unit_and_media_items() {
        let mut request = AiRequest::new(
            "gpt-test",
            vec![
                message(Role::System, "system prompt"),
                message(Role::Developer, "developer rules"),
                AiItem {
                    role: Role::User,
                    content: MessageContent::Blocks(vec![
                        ContentBlock::Text {
                            text: "inspect this image".to_owned().into(),
                            cache_control: None,
                        },
                        ContentBlock::Image {
                            source: MediaSource::FileId {
                                file_id: "sha256:deadbeef".to_owned(),
                                detail: None,
                            },
                            detail: None,
                            cache_control: None,
                        },
                    ]),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                },
                AiItem {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(vec![
                        ContentBlock::Thinking {
                            thinking: "plan".to_owned(),
                            signature: Some("sig-1".to_owned()),
                        },
                        ContentBlock::Text {
                            text: "answer".to_owned().into(),
                            cache_control: None,
                        },
                        ContentBlock::ToolUse {
                            id: "call_1".to_owned().into(),
                            name: "lookup".to_owned(),
                            input: serde_json::json!({"q": "rust"}),
                            cache_control: None,
                        },
                    ]),
                    tool_calls: Some(vec![ToolCall::json("call_1", "lookup", "{\"q\":\"rust\"}")]),
                    tool_call_id: None,
                    meta: None,
                },
                AiItem::function_call_output("call_1", serde_json::json!({"ok": true})),
            ],
        );
        request.instructions = Some("top instructions".to_owned());
        request.generation.temperature = Some(0.25);
        request.parameters.cache.key = Some("cache-key-a".to_owned());

        let view = CanonicalPrefixView::from_request(request.clone());

        assert_eq!(view.item_count(), request.items.len());
        assert_eq!(view.leading_control_items(), 2);
        assert_eq!(
            view.leading_control_units(),
            canonical::history_unit_count(&request.items[..2])
        );
        assert_eq!(
            view.controls_hash(),
            canonical::cache_controls_hash(&request)
        );
        assert_eq!(
            view.history_controls_hash(),
            canonical::history_request_controls_hash(&request)
        );
        assert_eq!(view.item_hashes(), canonical::item_hashes(&request.items));
        assert_eq!(
            view.total_units(),
            canonical::history_unit_count(&request.items)
        );
        // 偏移数组每段严格等于对应前缀的 canonical unit 数。
        for item_idx in 0..=request.items.len() {
            assert_eq!(
                view.unit_offsets()[item_idx],
                canonical::history_unit_count(&request.items[..item_idx])
            );
        }
        // 多单元助手消息（item 3）占据 3 个连续 unit（thinking + text + tool_call）。
        assert_eq!(view.item_unit_range(3), Some(3..6));
        assert_eq!(view.item_index_for_unit(3), 3);
        assert_eq!(view.item_index_for_unit(4), 3);
        assert_eq!(view.item_index_for_unit(5), 3);
        assert_eq!(view.item_index_for_unit(6), 4);
        assert_eq!(
            view.item_index_for_unit(view.total_units()),
            request.items.len()
        );
    }

    #[test]
    fn longest_common_units_and_first_divergence_boundaries() {
        let base = AiRequest::new(
            "model",
            vec![
                message(Role::System, "sys"),
                message(Role::User, "q1"),
                AiItem {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(vec![
                        ContentBlock::Thinking {
                            thinking: "thought".to_owned(),
                            signature: None,
                        },
                        ContentBlock::Text {
                            text: "reply".to_owned().into(),
                            cache_control: None,
                        },
                    ]),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                },
                message(Role::User, "q2"),
            ],
        );
        let base_view = CanonicalPrefixView::from_request(base.clone());

        // 1. 完全一致无分叉。
        assert_eq!(base_view.longest_common_units_with(&base_view), 5);
        assert_eq!(base_view.first_divergence_with(&base_view), None);

        // 2. 空请求边界。
        let empty = CanonicalPrefixView::from_request(AiRequest::new("model", Vec::new()));
        assert_eq!(empty.longest_common_units_with(&empty), 0);
        assert_eq!(empty.first_divergence_with(&empty), None);
        assert_eq!(
            empty.first_divergence_with(&base_view),
            Some(PrefixDivergence {
                unit_index: 0,
                item_index: 0,
                in_leading_controls: false,
            })
        );

        // 3. 分叉落在前导 system 控制区。
        let mut sys_changed = base.clone();
        sys_changed.items[0] = message(Role::System, "different sys");
        let sys_view = CanonicalPrefixView::from_request(sys_changed);
        assert_eq!(
            base_view.first_divergence_with(&sys_view),
            Some(PrefixDivergence {
                unit_index: 0,
                item_index: 0,
                in_leading_controls: true,
            })
        );

        // 4. 分叉落在多单元助手消息的第 2 个 unit（text 改变，thinking 相同）。
        let mut mid_item = base.clone();
        mid_item.items[2] = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Thinking {
                    thinking: "thought".to_owned(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "edited reply".to_owned().into(),
                    cache_control: None,
                },
            ]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let mid_view = CanonicalPrefixView::from_request(mid_item);
        assert_eq!(base_view.longest_common_units_with(&mid_view), 3);
        assert_eq!(
            base_view.first_divergence_with(&mid_view),
            Some(PrefixDivergence {
                unit_index: 3,
                item_index: 2,
                in_leading_controls: false,
            })
        );

        // 5. 一个请求是另一个的严格前缀。
        let mut extended = base.clone();
        extended.items.push(message(Role::Assistant, "a2"));
        let extended_view = CanonicalPrefixView::from_request(extended);
        assert_eq!(base_view.longest_common_units_with(&extended_view), 5);
        assert_eq!(
            base_view.first_divergence_with(&extended_view),
            Some(PrefixDivergence {
                unit_index: 5,
                item_index: 4,
                in_leading_controls: false,
            })
        );
        assert_eq!(
            extended_view.first_divergence_with(&base_view),
            Some(PrefixDivergence {
                unit_index: 5,
                item_index: 4,
                in_leading_controls: false,
            })
        );
    }

    #[test]
    fn prefix_and_retry_cache_are_snapshot_local_even_with_the_same_parent() {
        let mut request = AiRequest::new(
            "model",
            vec![
                message(Role::User, ""),
                message(Role::User, "same"),
                message(Role::User, "same"),
            ],
        );
        request.parameters.continuation =
            Some(Continuation::PreviousResponse("same-parent".into()));
        let tenant_a = Arc::new(request);
        let view = CanonicalPrefixView::new(tenant_a.clone());
        let retry = view.retry_request_hash().unwrap();
        assert_eq!(retry, canonical::retry_request_hash(&tenant_a).unwrap());
        let shared = view.refresh_if_stale(&tenant_a);
        assert!(std::ptr::eq(
            view.history_prefixes(),
            shared.history_prefixes()
        ));
        for i in 0..=tenant_a.items.len() {
            assert_eq!(
                view.history_prefixes()[i],
                canonical::history_context_hash_with_count(&tenant_a.items[..i])
            );
        }
        // 即使客户端提供逐字相同的请求和父 ID，另一个租户也得到独立缓存。
        let mut tenant_b = Arc::new((*tenant_a).clone());
        let other = view.refresh_if_stale(&tenant_b);
        assert!(!std::ptr::eq(
            view.history_prefixes(),
            other.history_prefixes()
        ));
        assert_eq!(other.retry_request_hash().unwrap(), retry);
        Arc::make_mut(&mut tenant_b).items.swap(0, 1);
        let edited = other.refresh_if_stale(&tenant_b);
        assert_ne!(edited.retry_request_hash().unwrap(), retry);
        assert_ne!(edited.history_prefixes(), view.history_prefixes());
        assert_eq!(shared.retry_request_hash().unwrap(), retry);
    }

    #[test]
    fn invalidates_and_recomputes_after_arc_make_mut_rewrites() {
        let mut request = Arc::new(AiRequest::new("model", vec![message(Role::User, "hello")]));
        let original_view = CanonicalPrefixView::new(Arc::clone(&request));
        let original_hashes = original_view.item_hashes_arc();
        let original_controls = original_view.controls_hash();

        // 未改写时复用同一视图与底层摘要缓冲。
        let reused = CanonicalPrefixView::for_request(Some(&original_view), &request);
        assert!(reused.matches_request(&request));
        assert!(Arc::ptr_eq(&original_hashes, &reused.item_hashes_arc()));

        // 模拟 Request Hook 或 GenerationChain 改写（追加消息 / 改写 instructions / 回填续接）。
        {
            let mutable = Arc::make_mut(&mut request);
            mutable.instructions = Some("hook injected".to_owned());
            mutable.items.push(message(Role::Assistant, "world"));
            mutable.parameters.continuation =
                Some(Continuation::PreviousResponse("gen_prev".to_owned()));
        }

        // 旧视图自动失效，不再匹配新快照。
        assert!(!original_view.matches_request(&request));

        let refreshed = original_view.refresh_if_stale(&request);
        assert!(refreshed.matches_request(&request));
        assert_ne!(refreshed.controls_hash(), original_controls);
        assert_eq!(refreshed.item_count(), 2);
        assert_eq!(
            refreshed.item_hashes(),
            canonical::item_hashes(&request.items)
        );
        // 原视图快照保持不可变。
        assert_eq!(original_view.item_count(), 1);
        assert_eq!(original_view.controls_hash(), original_controls);
    }

    #[test]
    fn item_unit_range_handles_out_of_bounds_and_usize_max() {
        let view = CanonicalPrefixView::from_request(AiRequest::new(
            "model",
            vec![message(Role::User, "hello")],
        ));
        assert_eq!(view.item_unit_range(0), Some(0..1));
        assert_eq!(view.item_unit_range(1), None);
        assert_eq!(view.item_unit_range(usize::MAX), None);

        let empty = CanonicalPrefixView::from_request(AiRequest::new("model", Vec::new()));
        assert_eq!(empty.item_unit_range(0), None);
        assert_eq!(empty.item_unit_range(usize::MAX), None);
    }

    #[test]
    fn total_units_computes_without_initializing_item_hashes() {
        let mut assistant = message(Role::Assistant, "answer");
        assistant.content = super::super::MessageContent::Blocks(vec![
            super::super::ContentBlock::Thinking {
                thinking: "step 1".into(),
                signature: None,
            },
            super::super::ContentBlock::Text {
                text: Arc::new("part 1".into()),
                cache_control: None,
            },
            super::super::ContentBlock::Text {
                text: Arc::new("part 2".into()),
                cache_control: None,
            },
        ]);
        let view = CanonicalPrefixView::from_request(AiRequest::new(
            "model",
            vec![
                message(Role::System, "sys"),
                message(Role::User, "hello"),
                assistant,
            ],
        ));

        assert!(view.inner.item_index.get().is_none());
        let units = view.total_units();
        assert!(
            view.inner.item_index.get().is_none(),
            "total_units() must not trigger full item_hashes computation"
        );
        assert_eq!(units, view.item_hashes().len());
        assert!(units >= 4);
    }
}
