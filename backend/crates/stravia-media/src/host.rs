use crate::{MediaDerivativeStore, MediaRunSnapshotStore, MediaUnderstandingService};
use async_trait::async_trait;
use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use stravia_runtime_contract::agent::{
    AgentDefinitionId, AgentEventStream, AgentInput, AgentRunError, AgentTurnId,
};
use stravia_runtime_contract::artifact::{ArtifactError, ArtifactId, ArtifactReader, ArtifactRef};
use stravia_runtime_contract::{Principal, thinking::ThinkingLevel};

#[async_trait]
pub trait MediaAgentHost: Send + Sync {
    async fn definition_model_with_thinking_level(
        &self,
        id: &AgentDefinitionId,
    ) -> Option<(String, ThinkingLevel)>;
    async fn definition_model_with_thinking_level_for_principal(
        &self,
        _principal: &Principal,
        id: &AgentDefinitionId,
    ) -> Option<(String, ThinkingLevel)> {
        self.definition_model_with_thinking_level(id).await
    }
    async fn parent_artifact_ids(
        &self,
        principal: &Principal,
        parent: &AgentTurnId,
        definition: &AgentDefinitionId,
    ) -> Result<Vec<ArtifactId>, AgentRunError>;
    /// 批量查询当前 Principal 可见的已提交父 Turn 及其 Definition，供续接时判定模态。
    /// 不可见的 Turn 不返回；读取失败时返回错误，不代替执行时的父链校验。
    async fn parent_definitions(
        &self,
        principal: &Principal,
        parents: &[AgentTurnId],
    ) -> Result<Vec<(AgentTurnId, AgentDefinitionId)>, AgentRunError>;
    fn run(&self, input: AgentInput) -> AgentEventStream;
}

#[async_trait]
pub trait MediaArtifactHost: Send + Sync {
    async fn create_ready_bytes(
        &self,
        principal: &Principal,
        mime_type: &str,
        bytes: Bytes,
        retention: Duration,
    ) -> Result<ArtifactRef, ArtifactError>;
    async fn open(
        &self,
        principal: &Principal,
        id: &ArtifactId,
    ) -> Result<ArtifactReader, ArtifactError>;
    async fn extend_retention(
        &self,
        principal: &Principal,
        ids: &[ArtifactId],
        retention: Duration,
    ) -> Result<(), ArtifactError>;
}

#[derive(Clone)]
pub struct MediaTarget {
    pub provider_id: String,
    pub model: String,
    pub input_modalities: Vec<String>,
}
#[derive(Clone)]
pub struct MediaRoute {
    pub id: String,
    pub is_enabled: bool,
    /// Route 声明的输出模态为文本。图片输出的生成 Route 即使接受图片输入，也不能承担理解。
    pub text_output: bool,
    /// Route 用途是否为 `audio_transcription`（供 `audio-understanding(stt_bridge)` 绑定）。
    pub audio_transcription: bool,
    pub targets: Vec<MediaTarget>,
}

/// Configuration for `audio-understanding` STT bridge mode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SttBridgeAudioConfig {
    pub mode: crate::admin::AudioUnderstandingMode,
    pub stt_route_id: Option<String>,
    pub default_language: Option<String>,
    pub default_prompt: Option<String>,
    pub max_audio_duration_sec: Option<u32>,
}

/// Result returned by [`AudioSttBridgeHost::transcribe_source`].
#[derive(Debug, Clone)]
pub struct SttTranscriptResult {
    pub text: String,
    pub derivative_artifact_id: ArtifactId,
    pub audio_duration_ms: Option<i64>,
    pub cache_hit: bool,
    pub worker_id: Option<String>,
    pub stt_model_id: Option<String>,
}

/// Host seam used by `MediaUnderstandingService` to execute hidden STT
/// transcription with `audio_transcript_derivatives` write-once caching.
#[async_trait]
pub trait AudioSttBridgeHost: Send + Sync {
    async fn audio_config(&self) -> Result<SttBridgeAudioConfig, crate::MediaUnderstandingError>;
    async fn audio_config_for_principal(
        &self,
        _principal: &Principal,
    ) -> Result<SttBridgeAudioConfig, crate::MediaUnderstandingError> {
        self.audio_config().await
    }

    async fn transcribe_source(
        &self,
        principal: &Principal,
        source: &ArtifactRef,
        config: &SttBridgeAudioConfig,
        cancellation: stravia_runtime_contract::CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<SttTranscriptResult, crate::MediaUnderstandingError>;
}

/// Host seam used by `MediaReportValidator` to verify audio transcript
/// derivatives in `stt_bridge` mode without exposing derivative IDs in reports.
#[async_trait]
pub trait AudioTranscriptEvidenceHost: Send + Sync {
    /// Returns the internal derivative artifact ID if `source_id` has a
    /// verified persisted transcript derivative for `principal`.
    async fn find_verified_transcript_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
    ) -> Result<Option<ArtifactId>, ()>;
}

#[derive(Debug)]
pub struct MediaAuthorizationError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

#[async_trait]
pub trait MediaHost: Send + Sync {
    async fn service(&self) -> Option<MediaUnderstandingService>;
    async fn match_route(
        &self,
        principal: &Principal,
        model: &str,
    ) -> Result<Option<MediaRoute>, MediaAuthorizationError>;
    async fn active_route(&self, id: &str) -> Option<MediaRoute>;
    async fn audio_config(&self) -> SttBridgeAudioConfig {
        SttBridgeAudioConfig::default()
    }
    async fn audio_config_for_principal(&self, _principal: &Principal) -> SttBridgeAudioConfig {
        self.audio_config().await
    }
    async fn authorize_capability(&self, principal: &Principal) -> bool;
    async fn transparent_injection_enabled(&self, principal: &Principal) -> bool;
    async fn fetch_public_file(
        &self,
        url: &str,
        cancellation: &stravia_runtime_contract::CancellationToken,
    ) -> Result<(String, Bytes), crate::ingest::MediaBridgeError> {
        crate::ingest::fetch_public_file(url, cancellation).await
    }
}

#[derive(Clone)]
pub struct MediaRuntime {
    pub host: Arc<dyn MediaHost>,
    pub media_derivatives: Option<Arc<MediaDerivativeStore>>,
    pub media_run_snapshots: MediaRunSnapshotStore,
}
