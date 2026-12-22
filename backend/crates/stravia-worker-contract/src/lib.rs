#![forbid(unsafe_code)]

//! Pure transport-neutral wire protocol, DTOs, framing, and error contracts
//! shared between Stravia Platform and StraviaWorker.

pub mod constants;
pub mod error;
pub mod ids;
pub mod secret;
pub mod state;
pub mod version;

pub mod component;
pub mod control;
pub mod enrollment;
pub mod entitlement;
pub mod envelope;
pub mod extension;
pub mod llama_builds;
pub mod model_download;
pub mod model_ops;
pub mod snapshot;
pub mod stream;
pub mod task;
pub mod text;
pub mod transfer;

pub use constants::*;
pub use error::{HelloRejectCode, TaskCancelReason, TaskError, TaskErrorCategory, TaskErrorCode};
pub use ids::{
    ComponentId, DeviceId, ExtSessionId, InstanceId, JobId, PlatformProcessId, RequestId,
    RuntimeId, StreamId, TaskId, UploadReceipt, WorkerEngineId, WorkerId, WorkerModelId,
};
pub use secret::{REDACTED_PLACEHOLDER, RedactedSecret};
pub use state::{DeploymentMode, WorkerAdminState, WorkerCapability, WorkerConnectionState};
pub use version::{
    NegotiatedProtocol, ProtocolNegotiationError, ProtocolVersion, negotiate_protocol,
};

pub use component::{
    ComponentDrainMode, ComponentFinished, ComponentInstall, ComponentInstallSource,
    ComponentOutcome, ComponentPreflight, ComponentPreflightResult, ComponentProgress,
    ComponentProgressStage, ComponentUninstall, PreflightCheck, PreflightSeverity,
    UpstreamCompanionArchive,
};
pub use control::{
    ActiveExtSessionSummary, CapacityUpdate, CredentialRotate, CredentialRotated, DrainNotice,
    EntitlementUpdate, Heartbeat, Hello, HelloAck, InventoryUpdate, ReconcileDirectives,
    ServerGoingAway,
};
pub use enrollment::{EnrollRequest, EnrollResponse};
pub use entitlement::{
    EffectiveEntitlementBundle, NodePolicy, OfficialGrantEnvelope, OutboundProxyPolicy,
};
pub use envelope::{
    ControlFrameError, PlatformToWorkerMessage, WorkerToPlatformMessage, decode_control_frame,
    decode_platform_message, decode_worker_message, encode_control_frame, encode_platform_message,
    encode_worker_message,
};
pub use extension::{ExtCancel, ExtEvent, ExtOutcome, ExtRequest, ExtResponse, PayloadEncoding};
pub use model_download::{
    ActiveDownloadJobSnapshot, DownloadJobState, FileChecksum, HubFileEntry, HubGatedCredential,
    HubKind, HubRepoSummary, HubResolveOutcome, HubResolveQuery, HubResolveRequest,
    HubResolveResponse, MirrorCandidate, MirrorPreference, ModelDownloadAck, ModelDownloadCancel,
    ModelDownloadFile, ModelDownloadFinished, ModelDownloadOutcome, ModelDownloadPause,
    ModelDownloadProgress, ModelDownloadResume, ModelDownloadStage, ModelDownloadStart,
};
pub use model_ops::{
    LocalModelCandidate, ModelDeleteRequest, ModelDeleteResponse, ModelImportLocalRequest,
    ModelImportLocalResponse, ModelProbeLocalRequest, ModelProbeLocalResponse, StorageGcRequest,
    StorageGcResponse,
};
pub use snapshot::{
    AcceleratorBackend, CapabilitySlot, GpuDeviceSnapshot, GpuDeviceTelemetry, HardwareSnapshot,
    InstalledComponentSnapshot, InstalledEngineRuntimeSnapshot, ModelCapabilityMetadata,
    ModelInstallState, ModelLicenseClass, ModelPurposeKind, ModelSourceKind, ModelSourceMetadata,
    NodeSnapshot, RuntimeSnapshot, StorageSnapshot, TelemetrySnapshot, WorkerModelSnapshot,
};
pub use stream::{
    AudioFormat, BINARY_FLAG_COMPRESSED, BINARY_FLAG_DISCONTINUITY, BINARY_FLAG_FINAL,
    BINARY_STREAM_HEADER_LEN, BINARY_STREAM_HEADER_VERSION, BinaryFrameKind, BinaryHeaderError,
    BinaryStreamHeader, MAX_BINARY_FRAME_PAYLOAD_BYTES, OpenStream, OpenStreamAck,
    OpenStreamRejected, STREAM_NAMESPACE_CORE_TTS, StreamControlMessage, StreamEof, StreamError,
    StreamMeta,
};
pub use task::{
    InlinePayloadError, MediaPreprocessTaskPayload, SttResponseFormat, SttTaskPayload, TaskAck,
    TaskCancel, TaskFinished, TaskOutcome, TaskPayload, TaskProgress, TaskProgressStage,
    TaskResultOutput, TaskSubmit, TaskUsageMetrics, TimestampGranularity, TranscriptStreamEvent,
    TtsTaskPayload, validate_compressed_text_payload_bytes, validate_inline_payload_bytes,
};
pub use text::{
    EmbeddingTaskPayload, MAX_TEXT_BATCH, RerankTaskPayload, ScoreKind, TextModelMetadata,
    TextResultItem, TextTaskResult, fits_inline, text_batch_limit,
};
pub use transfer::{
    ResolvedWorkerUrl, TransferAuthMode, TransferGrant, TransferMethod, TransferUploadResponse,
    UrlResolutionError, redact_url, resolve_stream_url, resolve_transfer_url,
};
