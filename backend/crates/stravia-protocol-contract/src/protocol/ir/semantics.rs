//! AiItem 是结构体；仅单块内容可构成原生独立项，混合内容仍按消息处理。
use super::{AiItem, ContentBlock, MessageContent, Role};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiItemKind {
    Message,
    FunctionCallOutput,
    AgentMessage,
    Compaction,
    CompactionTrigger,
    ConfigurationUpdate,
    ToolSearchCall,
    ToolSearchOutput,
    ItemReference,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiItemSemantics {
    /// 独立的 Open Responses 输入项，不依赖消息正文。
    pub native_input: bool,
    /// 自带原生输出形状与身份，不补通用消息元数据。
    pub native_output: bool,
    /// 不按普通消息拆分或投影到其他协议。
    pub standalone: bool,
    /// Open Responses 裁剪时保留完整载荷，包括工具结果。
    pub preserve_payload: bool,
    pub compaction: bool,
}

impl AiItemKind {
    pub const fn semantics(self) -> AiItemSemantics {
        let message = AiItemSemantics {
            native_input: false,
            native_output: false,
            standalone: false,
            preserve_payload: false,
            compaction: false,
        };
        let native = AiItemSemantics {
            native_input: true,
            native_output: true,
            standalone: true,
            preserve_payload: true,
            compaction: false,
        };
        match self {
            Self::Message => message,
            Self::FunctionCallOutput => AiItemSemantics {
                preserve_payload: true,
                ..message
            },
            Self::AgentMessage
            | Self::ConfigurationUpdate
            | Self::ToolSearchCall
            | Self::ToolSearchOutput => native,
            Self::Compaction | Self::CompactionTrigger => AiItemSemantics {
                compaction: true,
                ..native
            },
            Self::ItemReference => AiItemSemantics {
                native_output: false,
                ..native
            },
            // 扩展项须先校验注册状态，不能无条件保证可编码。
            Self::Unknown => AiItemSemantics {
                native_input: false,
                native_output: false,
                ..native
            },
        }
    }
}

pub fn item_kind(item: &AiItem) -> AiItemKind {
    let AiItem {
        role,
        content,
        tool_calls: _,
        tool_call_id,
        meta: _,
    } = item;
    let message = match role {
        Role::Tool if tool_call_id.is_some() => AiItemKind::FunctionCallOutput,
        Role::Tool | Role::Assistant | Role::User | Role::Developer | Role::System => {
            AiItemKind::Message
        }
    };
    let kind = match content {
        MessageContent::Text(_) => message,
        MessageContent::Blocks(blocks) => match blocks.as_slice() {
            [block] => standalone_kind(block).unwrap_or(message),
            _ => message,
        },
    };
    // ResponsesEncoder 先编码子代理消息与压缩项，再解析引用。
    if kind != AiItemKind::AgentMessage
        && !kind.semantics().compaction
        && item.item_reference().is_some()
    {
        AiItemKind::ItemReference
    } else {
        kind
    }
}

/// Anthropic 还需拒绝混在普通消息里的压缩块。
pub fn has_compaction(item: &AiItem) -> bool {
    matches!(&item.content, MessageContent::Blocks(blocks) if blocks.iter().any(|block|
        standalone_kind(block).is_some_and(|kind| kind.semantics().compaction)))
}

fn standalone_kind(block: &ContentBlock) -> Option<AiItemKind> {
    Some(match block {
        ContentBlock::AgentMessage(_) => AiItemKind::AgentMessage,
        ContentBlock::Compaction { .. } => AiItemKind::Compaction,
        ContentBlock::CompactionTrigger {} => AiItemKind::CompactionTrigger,
        ContentBlock::ConfigurationUpdate(_) => AiItemKind::ConfigurationUpdate,
        ContentBlock::ToolSearchCall { .. } => AiItemKind::ToolSearchCall,
        ContentBlock::ToolSearchOutput { .. } => AiItemKind::ToolSearchOutput,
        ContentBlock::Unknown { .. } => AiItemKind::Unknown,
        ContentBlock::Text { .. }
        | ContentBlock::Image { .. }
        | ContentBlock::Audio { .. }
        | ContentBlock::File { .. }
        | ContentBlock::Video { .. }
        | ContentBlock::Thinking { .. }
        | ContentBlock::Reasoning { .. }
        | ContentBlock::RedactedThinking { .. }
        | ContentBlock::PlatformToolActivity(_)
        | ContentBlock::ToolUse { .. }
        | ContentBlock::ToolResult { .. }
        | ContentBlock::ServerToolUse { .. }
        | ContentBlock::ServerToolResult { .. }
        | ContentBlock::Document { .. }
        | ContentBlock::SearchResult { .. }
        | ContentBlock::Citation { .. }
        | ContentBlock::ExecutableCode { .. }
        | ContentBlock::CodeExecutionResult { .. }
        | ContentBlock::ContainerUpload { .. }
        | ContentBlock::Refusal { .. } => return None,
    })
}
