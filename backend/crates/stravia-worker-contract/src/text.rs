//! 文本检索任务只传原文和冻结的模型身份，不传客户端凭据或设备设置。

use crate::{MAX_INLINE_PAYLOAD_BYTES, ModelCapabilityMetadata, ModelPurposeKind};
use serde::{Deserialize, Serialize};
use std::fmt;

/// 单任务候选数上限；实际向量批量还受内联结果预算限制。
pub const MAX_TEXT_BATCH: usize = 128;

/// 保守预留每个浮点数（含分隔符）及索引、类型和用量字段的 JSON 空间。
/// `None` 表示每项一个重排分数；无法容纳单条向量时返回零。
#[must_use]
pub const fn text_batch_limit(dimensions: Option<u32>) -> usize {
    let width = match dimensions {
        Some(0) => return 0,
        Some(value) => value as usize,
        None => 1,
    };
    let per_item = width.saturating_mul(25).saturating_add(96);
    let fit = (MAX_INLINE_PAYLOAD_BYTES - 128) / per_item;
    if fit < MAX_TEXT_BATCH {
        fit
    } else {
        MAX_TEXT_BATCH
    }
}

/// 原始单分类分数和经过一次二分类归一化的正类概率不可互换。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreKind {
    Logit,
    YesProbability,
}

/// 由节点根据具体权重和处理规则生成的能力快照，供绑定与派发双重校验。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextModelMetadata {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_kind: Option<ScoreKind>,
    pub pooling: String,
    pub max_input_tokens: u32,
}

impl ModelCapabilityMetadata {
    /// 仅当节点声明的单一用途与实际形状和处理规则一致时返回文本能力。
    #[must_use]
    pub fn text(&self) -> Option<TextModelMetadata> {
        let meta = TextModelMetadata::deserialize(self.extra.as_ref()?).ok()?;
        if meta.space_id.trim().is_empty() || meta.max_input_tokens == 0 {
            return None;
        }
        match (
            self.supported_purposes.as_slice(),
            meta.dimensions,
            meta.score_kind,
            meta.pooling.as_str(),
        ) {
            ([ModelPurposeKind::Embedding], Some(_), None, "cls" | "last" | "mean")
                if text_batch_limit(meta.dimensions) > 0 =>
            {
                Some(meta)
            }
            ([ModelPurposeKind::Rerank], None, Some(_), "rank") => Some(meta),
            _ => None,
        }
    }
}

/// 按原始输入顺序编码，不隐式插入查询指令。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingTaskPayload {
    pub input: Vec<String>,
    pub space_id: String,
}

impl fmt::Debug for EmbeddingTaskPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddingTaskPayload")
            .field("count", &self.input.len())
            .finish_non_exhaustive()
    }
}

/// 所有候选均须打分；平台在验证整批结果后排序并应用客户端的 top_n。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerankTaskPayload {
    pub query: String,
    pub documents: Vec<String>,
    pub space_id: String,
}

impl fmt::Debug for RerankTaskPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RerankTaskPayload")
            .field("count", &self.documents.len())
            .finish_non_exhaustive()
    }
}

/// 每项对应一个原始输入；索引从零开始且必须与提交顺序一致。
#[derive(Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TextResultItem {
    Embedding { index: u32, embedding: Vec<f32> },
    Rerank { index: u32, relevance_score: f32 },
}

impl fmt::Debug for TextResultItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Embedding { index, embedding } => f
                .debug_struct("Embedding")
                .field("index", index)
                .field("dimensions", &embedding.len())
                .finish(),
            Self::Rerank { index, .. } => f
                .debug_struct("Rerank")
                .field("index", index)
                .finish_non_exhaustive(),
        }
    }
}

impl<'de> Deserialize<'de> for TextResultItem {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // 与 TaskPayload 相同，绕开 serde 内部标签暂存浮点数导致的 arbitrary_precision 失真。
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Kind {
            Embedding,
            Rerank,
        }
        #[derive(Deserialize)]
        struct Item {
            kind: Kind,
            index: u32,
            embedding: Option<Vec<f32>>,
            relevance_score: Option<f32>,
        }
        let item = Item::deserialize(deserializer)?;
        let index = item.index;
        match (item.kind, item.embedding, item.relevance_score) {
            (Kind::Embedding, Some(embedding), None) => Ok(Self::Embedding { index, embedding }),
            (Kind::Rerank, None, Some(relevance_score)) => Ok(Self::Rerank {
                index,
                relevance_score,
            }),
            _ => Err(serde::de::Error::custom(
                "text result does not match its kind",
            )),
        }
    }
}

/// 内联整批结果。输入用量包含模板、特殊词元和每次配对的查询。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextTaskResult {
    pub input_tokens: u64,
    pub items: Vec<TextResultItem>,
}

impl TextTaskResult {
    /// 检查整批、原序、有限值、分数域、归一化和实际分词用量；不修正错误结果。
    #[must_use]
    pub fn matches_batch(&self, metadata: &TextModelMetadata, count: usize) -> bool {
        if count == 0
            || self.items.len() != count
            || count > text_batch_limit(metadata.dimensions)
            || !(count as u64..=count as u64 * u64::from(metadata.max_input_tokens))
                .contains(&self.input_tokens)
        {
            return false;
        }
        self.items
            .iter()
            .enumerate()
            .all(|(position, item)| match item {
                TextResultItem::Embedding { index, embedding } => {
                    *index as usize == position
                        && metadata.score_kind.is_none()
                        && metadata
                            .dimensions
                            .is_some_and(|d| d as usize == embedding.len())
                        && (embedding.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() - 1.0)
                            .abs()
                            <= 1e-4
                }
                TextResultItem::Rerank {
                    index,
                    relevance_score,
                } => {
                    *index as usize == position
                        && metadata.dimensions.is_none()
                        && match metadata.score_kind {
                            Some(ScoreKind::Logit) => relevance_score.is_finite(),
                            Some(ScoreKind::YesProbability) => {
                                (0.0..=1.0).contains(relevance_score)
                            }
                            None => false,
                        }
                }
            })
    }
}

/// 按控制帧的 JSON 编码计数，不分配正文副本。超限或不能编码时拒绝内联传输。
pub fn fits_inline(payload: &impl Serialize) -> bool {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            crate::validate_inline_payload_bytes(self.0).map_err(std::io::Error::other)?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Counter(0), payload).is_ok()
}
