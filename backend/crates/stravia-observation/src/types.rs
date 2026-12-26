//! Shared SQL-mapped identity and route classification enums used across observation and core.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum BackendKind {
    #[default]
    Provider,
    Worker,
}

impl BackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Worker => "worker",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "provider" => Some(Self::Provider),
            "worker" => Some(Self::Worker),
            _ => None,
        }
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::str::FromStr for BackendKind {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or("invalid backend kind")
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum RoutePurpose {
    Inference,
    ImageGeneration,
    WebSearch,
    AudioSpeech,
    AudioTranscription,
    Embedding,
    Rerank,
}

impl RoutePurpose {
    pub const ALL: [Self; 7] = [
        Self::Inference,
        Self::ImageGeneration,
        Self::WebSearch,
        Self::AudioSpeech,
        Self::AudioTranscription,
        Self::Embedding,
        Self::Rerank,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inference => "inference",
            Self::ImageGeneration => "image_generation",
            Self::WebSearch => "web_search",
            Self::AudioSpeech => "audio_speech",
            Self::AudioTranscription => "audio_transcription",
            Self::Embedding => "embedding",
            Self::Rerank => "rerank",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "inference" => Some(Self::Inference),
            "image_generation" => Some(Self::ImageGeneration),
            "web_search" => Some(Self::WebSearch),
            "audio_speech" => Some(Self::AudioSpeech),
            "audio_transcription" => Some(Self::AudioTranscription),
            "embedding" => Some(Self::Embedding),
            "rerank" => Some(Self::Rerank),
            _ => None,
        }
    }

    pub const fn is_audio(self) -> bool {
        matches!(self, Self::AudioSpeech | Self::AudioTranscription)
    }

    /// 两种文本检索用途仅能绑定节点引擎，不进入对话模型目录。
    pub const fn is_text_retrieval(self) -> bool {
        matches!(self, Self::Embedding | Self::Rerank)
    }

    pub const fn supports_worker_engine_phase1(self) -> bool {
        self.is_audio() || self.is_text_retrieval()
    }
}
