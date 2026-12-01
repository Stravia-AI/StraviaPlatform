#![forbid(unsafe_code)]

//! Pure transport-neutral wire protocol, DTOs, framing, and error contracts
//! shared between Stravia Platform and StraviaWorker.

pub mod constants;
pub mod error;
pub mod ids;
pub mod secret;
pub mod state;
pub mod version;

pub mod enrollment;
pub mod entitlement;
pub mod snapshot;
// Ticket 03 modules anchor (stream, transfer)
pub mod stream;
pub mod transfer;
// Ticket 04 modules anchor (component, extension, task)
pub mod component;
pub mod extension;
pub mod task;
// Ticket 05 modules anchor (model_download, model_ops)
pub mod model_download;
pub mod model_ops;
// Ticket 06 modules anchor (control, envelope)

pub use constants::*;
pub use error::{HelloRejectCode, TaskCancelReason, TaskError, TaskErrorCategory, TaskErrorCode};
pub use ids::{
    ComponentId, DeviceId, ExtSessionId, InstanceId, JobId, PlatformProcessId, RequestId,
    RuntimeId, StreamId, TaskId, UploadReceipt, WorkerEngineId, WorkerId, WorkerModelId,
};
pub use secret::{REDACTED_PLACEHOLDER, RedactedSecret};
pub use state::{
    DeploymentMode, OffloadPolicy, WorkerAdminState, WorkerCapability, WorkerConnectionState,
};
pub use version::{
    NegotiatedProtocol, ProtocolNegotiationError, ProtocolVersion, negotiate_protocol,
};

pub use enrollment::{EnrollRequest, EnrollResponse};
pub use entitlement::{
    EffectiveEntitlementBundle, NodePolicy, OfficialGrantEnvelope, OutboundProxyPolicy,
};
pub use snapshot::{
    AcceleratorBackend, CapabilitySlot, GpuDeviceSnapshot, GpuDeviceTelemetry, HardwareSnapshot,
    InstalledComponentSnapshot, InstalledEngineRuntimeSnapshot, ModelCapabilityMetadata,
    ModelInstallState, ModelLicenseClass, ModelPurposeKind, ModelSourceKind, ModelSourceMetadata,
    NodeSnapshot, RuntimeSnapshot, StorageSnapshot, TelemetrySnapshot, WorkerModelSnapshot,
};
// Ticket 03 re-exports anchor
pub use stream::{
    AudioFormat, BINARY_FLAG_COMPRESSED, BINARY_FLAG_DISCONTINUITY, BINARY_FLAG_FINAL,
    BINARY_STREAM_HEADER_LEN, BINARY_STREAM_HEADER_VERSION, BinaryFrameKind, BinaryHeaderError,
    BinaryStreamHeader, MAX_BINARY_FRAME_PAYLOAD_BYTES, OpenStream, OpenStreamAck,
    OpenStreamRejected, STREAM_NAMESPACE_CORE_TTS, StreamControlMessage, StreamEof, StreamError,
    StreamMeta,
};
pub use transfer::{
    ResolvedWorkerUrl, TransferAuthMode, TransferGrant, TransferMethod, TransferUploadResponse,
    UrlResolutionError, redact_url, resolve_stream_url, resolve_transfer_url,
};
// Ticket 04 re-exports anchor
pub use component::{
    ComponentDrainMode, ComponentFinished, ComponentInstall, ComponentInstallSource,
    ComponentOutcome, ComponentPreflight, ComponentPreflightResult, ComponentProgress,
    ComponentProgressStage, ComponentUninstall, PreflightCheck, PreflightSeverity,
};
pub use extension::{ExtCancel, ExtEvent, ExtOutcome, ExtRequest, ExtResponse, PayloadEncoding};
pub use task::{
    InlinePayloadError, MediaPreprocessTaskPayload, SttResponseFormat, SttTaskPayload, TaskAck,
    TaskCancel, TaskFinished, TaskOutcome, TaskPayload, TaskProgress, TaskProgressStage,
    TaskResultOutput, TaskSubmit, TaskUsageMetrics, TimestampGranularity, TranscriptStreamEvent,
    TtsTaskPayload, validate_compressed_text_payload_bytes, validate_inline_payload_bytes,
};
// Ticket 05 re-exports anchor
pub use model_download::{
    ActiveDownloadJobSnapshot, DownloadJobState, FileChecksum, HubFileEntry, HubGatedCredential,
    HubKind, HubRepoSummary, HubResolveOutcome, HubResolveQuery, HubResolveRequest,
    HubResolveResponse, MirrorCandidate, MirrorPreference, ModelDownloadCancel, ModelDownloadFile,
    ModelDownloadFinished, ModelDownloadOutcome, ModelDownloadPause, ModelDownloadProgress,
    ModelDownloadResume, ModelDownloadStage, ModelDownloadStart,
};
pub use model_ops::{
    LocalModelCandidate, ModelDeleteRequest, ModelDeleteResponse, ModelImportLocalRequest,
    ModelImportLocalResponse, ModelProbeLocalRequest, ModelProbeLocalResponse, StorageGcRequest,
    StorageGcResponse,
};
// Ticket 06 re-exports anchor
