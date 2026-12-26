//! Worker control plane, authentication, transfers, telemetry, and download scheduling.

pub mod auth;
pub mod bootstrap;
mod control_plane;
pub mod crypto;
pub mod download_scheduler;
pub mod ephemeral_store;
mod view;
pub use view::WorkerRuntimeView;
pub mod model_card_sanitizer;
pub mod registry;
pub mod seams;
pub mod settings;
pub mod store;
pub mod streams;
pub mod telemetry;
#[cfg(feature = "test-support")]
pub mod testing;
pub mod transfers;
pub mod types;
pub mod upstream_source;

pub use auth::{
    AuthenticatedWorker, WorkerAuthError, WorkerAuthKind, WorkerAuthService, parse_bearer_header,
    query_contains_forbidden_credential,
};
pub use bootstrap::SidecarBootstrapManager;
pub use control_plane::WorkerControlPlane;
pub use download_scheduler::{
    MAX_DOWNLOAD_RETRY_ATTEMPTS, PersistedDownloadRequestSpec, WorkerDownloadScheduler,
    official_hosts_for_hub,
};
pub use ephemeral_store::{
    EphemeralFileMetadata, EphemeralStagingGuard, EphemeralStoreError, EphemeralTransferStore,
    StoredEphemeralFile,
};
pub use model_card_sanitizer::{
    SanitizedModelCard, is_safe_markdown_link_url, sanitize_model_card_markdown,
};
pub use registry::{
    ControlCloseFrame, ControlFrame, ControlFrameSink, ControlFrameSource, ControlTransportError,
    WorkerCapacityChanged, WorkerComponentJobHandle, WorkerControlPlaneConfig, WorkerControlSeams,
    WorkerControlStream, WorkerDispatchError, WorkerEvent, WorkerRuntimeConnectionState,
    WorkerRuntimeSnapshot, WorkerTaskHandle,
};
pub use seams::{
    CE_MAX_ONLINE_WORKERS, CeSingleWorkerAdmissionPolicy, CeWorkerEntitlementProvider,
    LocalEphemeralTransferCleaner, MaintenanceSweepHook, NoopEphemeralTransferCleaner,
    NoopMaintenanceSweepHook, NoopWorkerDeleteGuard, OrphanEphemeralFileCleaner,
    WorkerAdmissionPolicy, WorkerAdmissionRejection, WorkerAdmissionRequest, WorkerDeleteGuard,
    WorkerEntitlementContext, WorkerEntitlementProvider, WorkerExtensionContext,
    WorkerExtensionHandler, WorkerExtensionReconcileDecision, WorkerExtensionRegistry,
    WorkerExtensionStreamInfo, WorkerStream, WorkerStreamFrame, WorkerStreamSink,
    WorkerStreamSource,
};
pub use settings::{
    INSTANCE_ID_KEY, InvalidWorkerSettings, WORKER_DOWNLOAD_SETTINGS_KEY,
    WORKER_HUB_CREDENTIALS_KEY, WORKER_HUB_CREDENTIALS_KEY_SETTING, WorkerDownloadSettings,
    WorkerHubCredentialSummary, WorkerHubCredentialsSummary, delete_hub_credential,
    get_hub_credential_secret, get_hub_credential_summaries, load_instance_id,
    preserve_hub_credential, set_hub_credential,
};
pub use store::{DynWorkerStorage, SettingsStore, WorkerStorage, WorkerStore};
pub use streams::{
    ConsumedStreamDelivery, CoreStreamReceiver, IssuedStreamToken, OpenStreamRequest,
    OpenedCoreStream, PreparedCoreStream, StreamTokenBinding, StreamTokenError, WorkerStreamBroker,
    WorkerStreamOpenError,
};
pub use telemetry::{
    TELEMETRY_BUCKET_MS, TELEMETRY_RETENTION_DAYS, TELEMETRY_RETENTION_MS,
    TELEMETRY_RETENTION_SWEEP_GRACE_MS, TELEMETRY_RING_MAX_SAMPLES, TELEMETRY_RING_WINDOW_MS,
    WorkerGpuTelemetryHistoryPoint, WorkerGpuTelemetrySample, WorkerTelemetryBucketRecord,
    WorkerTelemetryGpuBucketRecord, WorkerTelemetryGpuDeviceInfo, WorkerTelemetryHistoryPoint,
    WorkerTelemetryHistoryView, WorkerTelemetryHistoryWindow, WorkerTelemetryMemoryState,
    WorkerTelemetryPointResolution, WorkerTelemetrySample, build_telemetry_history_points,
    floor_bucket_start_ms,
};
pub use transfers::{
    AuthorizedTransferDownload, AuthorizedTransferUpload, HttpByteRange, IssueDownloadGrantRequest,
    IssueUploadGrantRequest, IssuedWorkerDownloadGrant, IssuedWorkerUploadGrant,
    TransferServiceError, UnsatisfiableByteRange, Utf8StreamValidator, WorkerTransferService,
    mime_matches_allowed_prefixes, parse_http_byte_range, parse_upload_content_type,
    principal_from_grant_field, validate_upload_magic_and_mime,
};
pub use types::{
    AudioTranscriptDerivativeRecord, ConsumeEnrollmentResult, CreateManagedSidecarWorker,
    CreateWorker, CreateWorkerModelDownloadJob, DownloadTransferSource, EngineSpecSourceKind,
    IssueTransferGrant, IssuedEnrollmentToken, IssuedTransferGrant, IssuedWorkerCredential,
    ReportedWorkerModel, TransferDirection, TransferGrantStatus, TransferGrantSweepResult,
    TransitionDownloadJob, UpdateDownloadJobProgress, UpdateWorker, UpdateWorkerModelOperations,
    UpsertAudioTranscriptDerivative, UpsertWorkerEngineSpecCache, VerifiedWorkerCredential,
    WorkerCredentialRecord, WorkerCredentialStatus, WorkerDownloadJobStage,
    WorkerDownloadJobStatus, WorkerEngineSpecCacheRecord, WorkerEnrollmentTokenRecord,
    WorkerListFilter, WorkerModelDownloadJobRecord, WorkerModelLicenseAcceptanceRecord,
    WorkerModelRecord, WorkerModelSelectionPolicy, WorkerRecord, WorkerTransferGrantRecord,
    token_hash_for_raw,
};
pub use upstream_source::{
    DEFAULT_UPSTREAM_CACHE_TTL, GitHubAudioCppSource, ParsedAudioCppAsset, UpstreamEngineRelease,
    UpstreamEngineSpecsBundle, UpstreamReleaseAsset, WorkerEngineUpstreamSource, normalize_arch,
    normalize_os, parse_audio_cpp_asset_name, parse_hub_url_or_repo_id,
    parse_model_licenses_markdown,
};
