//! 受保护推理（Protected Reasoning）的签发来源与回放安全裁决原语。
//!
//! 这些类型与纯函数定义跨厂商/跨凭据回放签名推理块时的安全边界，属于运行时协议契约，
//! 不依赖任何持久化存储或观测子系统。

use serde::{Deserialize, Serialize};

use crate::protocol::ids::ProtocolIdentity;
use crate::protocol::ir::canonical::{hash_bytes, hash_hex};
use crate::protocol::ir::{
    AiItem, AiResponse, ContentBlock, LEGACY_HISTORY_MARKER_PREFIX, MessageContent,
    STRAVIA_HISTORY_REF_MD_PREFIX,
};

/// 判断不透明签名/密文字段是否为 Stravia 签发的私有历史引用令牌。
///
/// marker 令牌只是指向私有历史的指针，而非上游模型签发的受保护载荷。
pub fn is_history_marker_token(encrypted_content: &str) -> bool {
    encrypted_content.starts_with(STRAVIA_HISTORY_REF_MD_PREFIX)
        || encrypted_content.starts_with(LEGACY_HISTORY_MARKER_PREFIX)
}

/// 与来源清单复用同一摘要算法；空字符串没有可回放的受保护载荷。
/// Stravia 签发的 marker 令牌只是指向私有历史的指针，不是上游签发的载荷。
pub fn protected_payload_digest(block: &ContentBlock) -> Option<[u8; 32]> {
    let payload = match block {
        ContentBlock::Thinking {
            signature: Some(payload),
            ..
        }
        | ContentBlock::Reasoning {
            encrypted_content: Some(payload),
            ..
        }
        | ContentBlock::RedactedThinking { data: payload } => payload,
        _ => return None,
    };
    (!payload.is_empty() && !is_history_marker_token(payload))
        .then(|| hash_bytes(payload.as_bytes()))
}

/// Actual provider identity for protected reasoning replay. Stored only in private history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingSource {
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ProtocolIdentity>,
    pub actual_model: String,
    pub target_id: String,
    /// 能验证受保护推理的签发方作用域指纹：只含供应商、通道、协议、部署、凭据身份，以及协议
    /// 要求时的模型。代理、路由 Target、vendor 选项等不影响签名有效性，不参与比较。
    /// 旧记录没有该字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
    /// 本条目实际签发的载荷摘要；没有清单时无法证明载荷来源。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issued: Vec<String>,
}

/// 单个受保护载荷相对当前签发作用域的来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkingProvenance {
    Own,
    Foreign(String),
    Unknown,
}

impl ThinkingSource {
    const ITEM_META_KEY: &'static str = "__stravia_thinking_source";

    pub fn from_item(item: &AiItem) -> Option<Self> {
        serde_json::from_value(item.meta.as_ref()?.get(Self::ITEM_META_KEY)?.clone()).ok()
    }

    /// 来源跟随载荷而不是容器，插入已打标条目的其它载荷不能继承该条目的证明。
    pub fn provenance(&self, item: &AiItem, block: &ContentBlock) -> ThinkingProvenance {
        let Some(source) = Self::from_item(item) else {
            return ThinkingProvenance::Unknown;
        };
        if source.issued.is_empty()
            || protected_payload_digest(block)
                .is_none_or(|digest| !source.issued.contains(&hash_hex(&digest)))
        {
            return ThinkingProvenance::Unknown;
        }
        let same_scope = match &source.authority {
            Some(authority) => self.authority.as_ref() == Some(authority),
            // 旧记录只有整体 namespace：相等仍可证明，不等时拆不出签发作用域。
            None => source.namespace == self.namespace,
        };
        if same_scope {
            return ThinkingProvenance::Own;
        }
        if let Some(authority) = source.authority {
            return ThinkingProvenance::Foreign(authority);
        }
        ThinkingProvenance::Unknown
    }

    pub fn stamp_response(&self, response: &mut AiResponse) {
        for item in &mut response.items {
            if let MessageContent::Blocks(blocks) = &item.content
                && blocks.iter().any(|block| {
                    matches!(
                        block,
                        ContentBlock::Thinking { .. }
                            | ContentBlock::Reasoning { .. }
                            | ContentBlock::RedactedThinking { .. }
                    )
                })
                && Self::from_item(item).is_none()
            {
                self.stamp_item(item);
            }
        }
    }

    pub fn stamp_item(&self, item: &mut AiItem) {
        let mut source = self.clone();
        source.issued = match &item.content {
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(protected_payload_digest)
                .map(|digest| hash_hex(&digest))
                .collect(),
            _ => Vec::new(),
        };
        item.meta
            .get_or_insert_with(Default::default)
            .insert_graph_extension(
                Self::ITEM_META_KEY,
                serde_json::to_value(source).expect("thinking source is serializable"),
            )
            .expect("thinking source key is not reserved");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ir::Role;

    fn sample_source(authority: Option<&str>, namespace: &str) -> ThinkingSource {
        ThinkingSource {
            namespace: namespace.into(),
            protocol: None,
            actual_model: "claude-sonnet-4".into(),
            target_id: "p1:claude-sonnet-4".into(),
            authority: authority.map(str::to_owned),
            issued: Vec::new(),
        }
    }

    #[test]
    fn marker_tokens_and_empty_payloads_have_no_protected_digest() {
        let md_marker = format!("{STRAVIA_HISTORY_REF_MD_PREFIX}abc123 -->");
        let legacy_marker = format!("{LEGACY_HISTORY_MARKER_PREFIX}abc123-->");
        assert!(is_history_marker_token(&md_marker));
        assert!(is_history_marker_token(&legacy_marker));
        assert!(!is_history_marker_token("opaque-signature"));

        for block in [
            ContentBlock::Thinking {
                thinking: "step".into(),
                signature: None,
            },
            ContentBlock::Thinking {
                thinking: "step".into(),
                signature: Some(String::new()),
            },
            ContentBlock::Thinking {
                thinking: "step".into(),
                signature: Some(md_marker),
            },
            ContentBlock::Reasoning {
                summary: Vec::new(),
                content: Vec::new(),
                encrypted_content: Some(legacy_marker),
            },
            ContentBlock::RedactedThinking {
                data: String::new(),
            },
        ] {
            assert_eq!(protected_payload_digest(&block), None);
        }

        let valid = ContentBlock::Thinking {
            thinking: "step".into(),
            signature: Some("sig-1".into()),
        };
        assert_eq!(protected_payload_digest(&valid), Some(hash_bytes(b"sig-1")));
    }

    #[test]
    fn provenance_follows_issued_payload_and_authority_boundaries() {
        let own = sample_source(Some("auth-a"), "ns-a");
        let foreign = sample_source(Some("auth-b"), "ns-b");
        let block = ContentBlock::Thinking {
            thinking: "thought".into(),
            signature: Some("sig-own".into()),
        };
        let injected = ContentBlock::Thinking {
            thinking: "forged".into(),
            signature: Some("sig-forged".into()),
        };
        let mut item = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![block.clone()]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        assert_eq!(own.provenance(&item, &block), ThinkingProvenance::Unknown);

        own.stamp_item(&mut item);
        assert_eq!(own.provenance(&item, &block), ThinkingProvenance::Own);
        assert_eq!(
            foreign.provenance(&item, &block),
            ThinkingProvenance::Foreign("auth-a".into())
        );
        // 注入到已打标条目的未签发载荷不得继承来源证明。
        assert_eq!(
            own.provenance(&item, &injected),
            ThinkingProvenance::Unknown
        );

        // 兼容无 authority 字段的旧记录：相同 namespace 仍视为 Own，不同 namespace 返回 Unknown。
        let legacy_same = sample_source(None, "ns-legacy");
        let legacy_other = sample_source(None, "ns-other");
        let mut legacy_item = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![block.clone()]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        legacy_same.stamp_item(&mut legacy_item);
        assert_eq!(
            legacy_same.provenance(&legacy_item, &block),
            ThinkingProvenance::Own
        );
        assert_eq!(
            legacy_other.provenance(&legacy_item, &block),
            ThinkingProvenance::Unknown
        );
    }
}
