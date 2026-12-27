use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct ProviderOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic: Option<AnthropicProviderOptions>,
}

impl ProviderOptions {
    pub fn is_empty(&self) -> bool {
        self.anthropic.is_none()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct AnthropicProviderOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_edits: Option<Value>,
}
