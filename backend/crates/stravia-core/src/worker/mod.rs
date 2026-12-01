pub mod auth;
pub mod bootstrap;
#[cfg(test)]
mod control_plane_tests;
pub mod crypto;
pub mod in_memory;
pub mod registry;
pub mod seams;
pub mod settings;
#[cfg(test)]
mod tests;
pub mod types;

pub use auth::{
    AuthenticatedWorker, WorkerAuthError, WorkerAuthKind, WorkerAuthService, parse_bearer_header,
    query_contains_forbidden_credential,
};
pub use bootstrap::SidecarBootstrapManager;
pub use in_memory::InMemoryWorkerConnectionRegistry;
pub use registry::{
    ControlCloseFrame, ControlFrame, ControlFrameSink, ControlFrameSource, ControlTransportError,
    WorkerCapacityChanged, WorkerComponentJobHandle, WorkerConnectionRegistry,
    WorkerControlPlaneConfig, WorkerControlSeams, WorkerControlStream, WorkerDispatchError,
    WorkerEvent, WorkerRuntimeConnectionState, WorkerRuntimeSnapshot, WorkerTaskHandle,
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
    INSTANCE_ID_KEY, WORKER_DOWNLOAD_SETTINGS_KEY, WORKER_HUB_CREDENTIALS_KEY,
    WORKER_HUB_CREDENTIALS_KEY_SETTING, WorkerDownloadSettings, WorkerHubCredentialSummary,
    WorkerHubCredentialsSummary, delete_hub_credential, get_hub_credential_secret,
    get_hub_credential_summaries, load_instance_id, set_hub_credential,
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
