//! 用户自定义凭据规则：定义、校验与 SQLite/PostgreSQL 持久化。
//!
//! 规则文本本身就是用户要保护的秘密，因此这些类型刻意不实现 `Debug`。
#[cfg(feature = "sql-store")]
mod sql;
#[cfg(feature = "sql-store")]
pub use sql::SqlCustomRuleStore;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use stravia_runtime_contract::redaction::RedactionError;

use super::detection::CompiledCustomRules;
use super::policy::RedactionPolicy;

/// 检测只读取已编译规则；管理端写操作不属于这个接口。
#[async_trait::async_trait]
pub trait CustomRuleStore: Send + Sync {
    async fn compiled_for_policy(
        &self,
        policy: &RedactionPolicy,
    ) -> Result<Arc<CompiledCustomRules>, RedactionError>;
    async fn compiled_all_enabled(&self) -> Result<Arc<CompiledCustomRules>, RedactionError>;
}

/// 自定义规则 ID 前缀；内置规则 ID 不使用该前缀，命中记录与匹配测试据此区分来源。
pub const ID_PREFIX: &str = "custom.";

const MAX_NAME_CHARS: usize = 80;
const MAX_DESCRIPTION_CHARS: usize = 300;
const MAX_TEXT_CHARS: usize = 4096;
const MAX_REGEX_CHARS: usize = 2048;
const MAX_KEYWORDS: usize = 20;
const MAX_KEYWORD_CHARS: usize = 100;
/// 字节熵的理论上限（每字节 8 bit）。
const MAX_MIN_ENTROPY: f64 = 8.0;

/// 自定义规则的两种匹配方式。
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum CustomRuleSpec {
    /// 简易模式：逐字符串精确匹配（区分大小写），命中即整段替换。
    Simple { text: String },
    /// 规则模式：与内置规则一致的正则、提取分组、关键词与最小熵条件。
    Pattern {
        regex: String,
        #[serde(default)]
        secret_group: usize,
        #[serde(default)]
        keywords: Vec<String>,
        #[serde(default)]
        min_entropy: Option<f64>,
    },
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomRuleInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub spec: CustomRuleSpec,
}

fn default_enabled() -> bool {
    true
}

#[derive(Clone, Serialize)]
pub struct CustomRule {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub spec: CustomRuleSpec,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum CustomRuleError {
    #[error("Custom credential rule field `{field}` is invalid ({reason})")]
    Invalid {
        field: &'static str,
        reason: &'static str,
    },
    #[error("Custom credential rule not found")]
    NotFound,
    #[error("Custom credential rule already exists")]
    Conflict,
    #[error("Rule saved, but the result could not be loaded")]
    Committed,
    #[error("Custom credential rule storage failed")]
    Storage,
}

pub(super) fn invalid(field: &'static str, reason: &'static str) -> CustomRuleError {
    CustomRuleError::Invalid { field, reason }
}

fn normalize_metadata(name: &mut String, description: &mut String) -> Result<(), CustomRuleError> {
    *name = name.trim().to_owned();
    *description = description.trim().to_owned();
    if name.is_empty() {
        return Err(invalid("name", "required"));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(invalid("name", "too_long"));
    }
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(invalid("description", "too_long"));
    }

    Ok(())
}
impl CustomRuleInput {
    /// 规整文本字段并以真实检测器编译一遍；保存后的规则一定能被检测路径加载。
    pub fn validated(mut self) -> Result<Self, CustomRuleError> {
        normalize_metadata(&mut self.name, &mut self.description)?;
        match &mut self.spec {
            CustomRuleSpec::Simple { text } => {
                // 纯空白不是可辨识的凭据，整段替换会破坏所有请求的排版。
                if text.trim().is_empty() {
                    return Err(invalid("text", "required"));
                }
                if text.chars().count() > MAX_TEXT_CHARS {
                    return Err(invalid("text", "too_long"));
                }
            }
            CustomRuleSpec::Pattern {
                regex,
                keywords,
                min_entropy,
                ..
            } => {
                if regex.is_empty() {
                    return Err(invalid("regex", "required"));
                }
                if regex.chars().count() > MAX_REGEX_CHARS {
                    return Err(invalid("regex", "too_long"));
                }
                let mut normalized: Vec<String> =
                    Vec::with_capacity(keywords.len().min(MAX_KEYWORDS));
                for keyword in keywords.iter() {
                    let keyword = keyword.trim();
                    if keyword.is_empty() || normalized.iter().any(|seen| seen == keyword) {
                        continue;
                    }
                    if keyword.chars().count() > MAX_KEYWORD_CHARS {
                        return Err(invalid("keywords", "too_long"));
                    }
                    if normalized.len() == MAX_KEYWORDS {
                        return Err(invalid("keywords", "too_many"));
                    }
                    normalized.push(keyword.to_owned());
                }
                *keywords = normalized;
                if let Some(entropy) = *min_entropy
                    && !(entropy.is_finite() && (0.0..=MAX_MIN_ENTROPY).contains(&entropy))
                {
                    return Err(invalid("min_entropy", "out_of_range"));
                }
            }
        }
        CompiledCustomRules::compile([("", &self.spec)])?;
        Ok(self)
    }
}
