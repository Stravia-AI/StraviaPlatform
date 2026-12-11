pub mod admin;
mod admission;
pub mod agent;
pub mod audio_speech;
pub mod audio_transcription;
pub mod auth;
mod compaction;
pub mod config;
pub mod connect_client_apply;
mod content_store;
mod content_upgrade;
mod credential_mapping_upgrade;
pub mod data_paths;
pub mod db;
pub mod error;
pub mod flight_recorder;
mod gateway;
pub(crate) mod generation_chain;
pub mod history_marker;
mod history_recall;
pub(crate) mod history_retention;
pub(crate) mod history_tail;
pub mod hook;
mod interaction_observation;
pub mod logging;
pub mod mcp;
pub(crate) mod media;
pub mod media_generation;
mod memory;
pub mod migrations;
pub(crate) mod model_turn;
pub mod outbound_proxy;
pub mod performance;
pub mod platform_llm;
pub mod plugin;
pub mod policy;
pub mod pricing;
pub mod project;
pub mod project_features;
pub mod protocol;
pub mod provider_catalog;
pub mod provider_models;
pub mod proxy;
pub(crate) mod reversible_redaction;
pub mod router;
pub mod rpm;
mod run_usage;
mod runtime_cache;
mod runtime_config;
pub mod startup_progress;
pub mod storage;
pub(crate) mod storage_codec;
#[cfg(feature = "test-support")]
mod storage_test_faults;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod thinking;
pub(crate) mod tool_execution;
pub mod turn_chain;
pub(crate) mod web_access;
pub(crate) mod web_search;
pub mod worker;

pub use error::{ResourceBlocker, ResourceInUseError};
pub use project::{NoopProjectLifecycleHook, ProjectLifecycleHook};
pub use project_features::{
    AudioUnderstandingOverride, EffectiveHistoryRecallView, EffectiveProjectConfig,
    EffectiveProjectConfigResolver, EffectiveProjectConfigView, EffectiveReversibleRedactionConfig,
    EffectiveReversibleRedactionView, FeatureOverride, FeatureOverrideMode, HistoryRecallConfig,
    HistoryRecallProjectOverride, ImageUnderstandingOverride, MediaGenerationOverrides,
    MediaUnderstandingOverrides, ProjectFeatureOverrides, ReversibleRedactionProjectOverride,
    WebSearchOverride,
};
pub use gateway::{
    Gateway, GatewayBuilder, GatewayExtensionFactory, GatewayExtensions, PreparedGateway,
    RuntimeStorageKind,
};
pub use stravia_media::{
    ExecutionLocation, FALLBACK_WORKER_UNAVAILABLE_TO_LOCAL, MediaOffloadError,
    MediaPreprocessCapability, MediaPreprocessOutcome, MediaPreprocessRequest,
    MediaPreprocessorBackend, NoopMediaPreprocessorBackend, OffloadPolicy,
    execute_with_offload_policy,
};
pub(crate) use tool_execution::{PreparedMarkerExecution, StartedMarkerDelivery};
pub use web_access::{
    PublicReadFetchPolicyDecision, PublicReadFetchPolicyHook, PublicReadFetchPolicyRequest,
};
pub use worker::{
    AuthenticatedWorker, CE_MAX_ONLINE_WORKERS, CeSingleWorkerAdmissionPolicy,
    CeWorkerEntitlementProvider, ConsumedStreamDelivery, ControlCloseFrame, ControlFrame,
    ControlFrameSink, ControlFrameSource, ControlTransportError, EphemeralFileMetadata,
    EphemeralStoreError, EphemeralTransferStore, InMemoryWorkerConnectionRegistry,
    IssueDownloadGrantRequest, IssueUploadGrantRequest, IssuedStreamToken,
    IssuedWorkerDownloadGrant, IssuedWorkerUploadGrant, LocalEphemeralTransferCleaner,
    MaintenanceSweepHook, NoopEphemeralTransferCleaner, NoopMaintenanceSweepHook,
    NoopWorkerDeleteGuard, OpenStreamRequest, OpenedCoreStream, OrphanEphemeralFileCleaner,
    PreparedCoreStream, SidecarBootstrapManager, StoredEphemeralFile, StreamTokenBinding,
    StreamTokenError, TransferServiceError, WorkerAdmissionPolicy, WorkerAdmissionRejection,
    WorkerAdmissionRequest, WorkerAuthError, WorkerAuthKind, WorkerAuthService,
    WorkerCapacityChanged, WorkerComponentJobHandle, WorkerConnectionRegistry,
    WorkerControlPlaneConfig, WorkerControlSeams, WorkerControlStream, WorkerDeleteGuard,
    WorkerDispatchError, WorkerEntitlementContext, WorkerEntitlementProvider, WorkerEvent,
    WorkerExtensionContext, WorkerExtensionHandler, WorkerExtensionReconcileDecision,
    WorkerExtensionRegistry, WorkerExtensionStreamInfo, WorkerRuntimeConnectionState,
    WorkerRuntimeSnapshot, WorkerStream, WorkerStreamBroker, WorkerStreamFrame,
    WorkerStreamOpenError, WorkerStreamSink, WorkerStreamSource, WorkerTaskHandle,
    WorkerTransferService,
};
