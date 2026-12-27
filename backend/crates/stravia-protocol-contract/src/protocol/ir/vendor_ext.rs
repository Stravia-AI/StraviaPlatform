//! Vendor extensions — three-segment model.
//!
//! Every `AiRequest` and `AiResponse` carries a `VendorExtensions` bag that
//! holds fields which don't have a home in the canonical IR schema.
//!
//! ## Three segments
//!
//! - **`ingress`** — 尚未归入内容或响应元数据的源协议载体，以及旧快照的
//!   私有 wire 字段。请求控制在入口消费到 canonical `RequestParameters`；
//!   保留未知源值不代表允许将其透传到目标。
//!
//! - **`egress`** — private provider annotations and opaque context references.
//!   This metadata does not authorize extra upstream body fields or headers.
//!
//! - **`passthrough_safe`** — historical snapshot metadata. Despite the old
//!   name, it never grants unknown request fields target re-encoding permission.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// Chat 推理字段的显式空字符串或 null；不承载正文，也不表示 Thinking item。
/// 该私有载体可经过响应和流式元数据，但不得出现在公开协议资源中。
pub const CHAT_REASONING_FIELD_META: &str = "__stravia_chat_reasoning_field";

/// 仅限出站副本：被剥签的明文在所有非空 assistant Thinking 中的零基序号，按出现顺序排列。
/// 不含签发信息，不授予签名回放资格；不能把这些段当成原生延迟签名的一部分。
pub const STRIPPED_THINKING_ORDINALS: &str = "__stravia_stripped_thinking_ordinals";

/// 上游实际保存响应的结果；只用于续接资格，不覆盖本地 store，也不进入公开资源。
pub const OPEN_RESPONSES_PROVIDER_STORE_META: &str = "__open_responses_provider_store";

// 保留旧快照和插件的扁平 ingress 布局；同一条声明生成双向映射，避免读写键漂移。
macro_rules! ingress_carriers {
    ($($kind:ident => $key:literal),+ $(,)?) => {
        /// 模型可读的请求副本。新增变体时必须同步穷举其凭据扫描策略。
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum IngressCarrier { $($kind),+ }

        impl IngressCarrier {
            pub const fn key(self) -> &'static str {
                match self { $(Self::$kind => $key),+ }
            }

            pub fn from_key(key: &str) -> Option<Self> {
                match key {
                    $($key => Some(Self::$kind),)+
                    _ => None,
                }
            }
        }
    };
}

ingress_carriers! {
    AnthropicSystem => "__anthropic_raw_system",
    AnthropicMessages => "__anthropic_raw_messages",
    AnthropicContextEdits => "__anthropic_context_edits",
    GoogleSystemInstruction => "__google_raw_system_instruction",
    GoogleGenerationConfig => "__google_generation_config",
    Prediction => "prediction",
    ResponseFormat => "response_format",
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VendorExtensions {
    /// Extra fields from the ingress body (client side).
    pub ingress: HashMap<String, Value>,
    /// Private provider annotations, not an egress request body.
    pub egress: HashMap<String, Value>,
    /// Historical metadata, not an upstream request-parameter authority.
    pub passthrough_safe: HashMap<String, Value>,
}

impl IngressCarrier {
    pub fn insert(self, ingress: &mut HashMap<String, Value>, value: Value) {
        ingress.insert(self.key().into(), value);
    }

    pub fn take(self, ingress: &mut HashMap<String, Value>) -> Option<Value> {
        ingress.remove(self.key())
    }
}

impl VendorExtensions {
    pub fn is_empty(&self) -> bool {
        self.ingress.is_empty() && self.egress.is_empty() && self.passthrough_safe.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ingress_carriers_preserve_snapshot_keys_and_opaque_extensions() {
        use IngressCarrier::*;
        let snapshot = json!({
            "ingress": {
                "__anthropic_raw_system": 1, "__anthropic_raw_messages": 2,
                "__anthropic_context_edits": 3, "__google_raw_system_instruction": 4,
                "__google_generation_config": 5, "prediction": 6, "response_format": 7,
                "opaque": 8
            },
            "egress": {}, "passthrough_safe": {}
        });
        let mut vendor: VendorExtensions = serde_json::from_value(snapshot.clone()).unwrap();
        for (index, carrier) in [
            AnthropicSystem,
            AnthropicMessages,
            AnthropicContextEdits,
            GoogleSystemInstruction,
            GoogleGenerationConfig,
            Prediction,
            ResponseFormat,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(carrier.take(&mut vendor.ingress), Some(json!(index + 1)));
            assert_eq!(IngressCarrier::from_key(carrier.key()), Some(carrier));
            carrier.insert(&mut vendor.ingress, json!(index + 1));
        }
        assert_eq!(IngressCarrier::from_key("opaque"), None);
        assert_eq!(serde_json::to_value(vendor).unwrap(), snapshot);
    }
}
